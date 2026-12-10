import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { and, eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { manifestsEqual, MAX_UNIVERSE_TEMPLATES, templateBlobRef, workspaceLeaves, workspaceManifest, type TemplateManifestEntry } from "@lightspeed-ai/platform-shared";
import { organizationFixture } from "../test/organization-fixture.js";
import { userSubject } from "../test/subject-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { applyNewUniverseTemplates, runTemplatePass } from "./templates.js";
import { contentHash } from "./template-plan.js";
import { TEMPLATE_STORE_UNIVERSE_ID, templateStoreUniverseId } from "./template-store.js";
import { emptyManifest, type VfsManifest } from "./vfs.js";

/// The fake runtime: each universe's credentials, model defaults, MCP
/// servers, profiles, shared vaults, workspaces, snapshots and blobs.
interface RuntimeUniverse {
  handle: string;
  credentials: Map<string, Record<string, any>>;
  defaults: { agentRun?: unknown; speechToText?: unknown; revision: number };
  servers: Map<string, Record<string, any>>;
  profiles: Map<string, Record<string, any>>;
  vaults: Array<{ vaultId: string; handle: string }>;
  workspaces: Map<string, { revision: number; head: string; displayName: string | null }>;
  snapshots: Map<string, VfsManifest>;
  blobs: Set<string>;
  /// The bytes of blobs written with `blobs/upload` or put into the template
  /// store by a test, which `blobs/read` serves.
  bytes: Map<string, Uint8Array>;
}
let fixture: Awaited<ReturnType<typeof organizationFixture>>;
let runtime: Map<string, RuntimeUniverse>;
let requests: Array<ReturnType<typeof decodeHttpRequest>>;
/// Writes the runtime refuses, as `<operation>:<id>`, with the refusal's kind.
let refusals: Map<string, string>;
/// Operations that fail as if the runtime could not be reached.
let unreachable: Set<string>;

const universes = { work: "11111111-1111-4111-8111-111111111111", lab: "11111111-1111-4111-8111-111111111112", b: "11111111-1111-4111-8111-111111111113", mine: "11111111-1111-4111-8111-111111111114" };
const created = "22222222-2222-4222-8222-222222222222";
const analystKeys = "aaaaaaaa-0000-4000-8000-000000000001";
/// The deployment's shared vaults.
const sharedVaults = [{ vaultId: analystKeys, handle: "analyst-keys" }];

function runtimeUniverse(handle: string): RuntimeUniverse {
  return { handle, credentials: new Map(), defaults: { revision: 0 }, servers: new Map(), profiles: new Map(), vaults: [], workspaces: new Map(), snapshots: new Map([["empty", emptyManifest()]]), blobs: new Set(), bytes: new Map() };
}
function universeView(id: string) {
  return { universeId: id, handle: runtime.get(id)!.handle, metadata: {}, protected: false, expiresAtMs: null, createdAtMs: 1, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0 };
}
function notFound(detail: string) { return problemResponse({ status: 404, kind: "notFound", detail }); }
let snapshotCount = 0;
function refusal(operation: string, id: string) {
  const kind = refusals.get(`${operation}:${id}`);
  return kind ? problemResponse({ status: 400, kind, detail: `${id} refused: ${kind}` }) : undefined;
}

beforeEach(async () => {
  fixture = await organizationFixture();
  requests = []; refusals = new Map(); unreachable = new Set();
  runtime = new Map([[universes.work, runtimeUniverse("work")], [universes.lab, runtimeUniverse("lab")], [universes.b, runtimeUniverse("b-universe")], [universes.mine, runtimeUniverse("mine")]]);
  runtime.get(universes.work)!.vaults = [{ vaultId: analystKeys, handle: "analyst-keys" }];
  // Organization A has Work and Lab; B has one; a personal organization has Mine.
  await fixture.db.insert(schema.organization).values({ id: "personal-other", name: "Other", slug: "personal-other", personalUserId: "other", createdAt: new Date() });
  await fixture.db.insert(schema.universes).values([
    { organizationId: "organization-a", name: "Lab", handle: "lab", lightspeedUniverseId: universes.lab },
    { organizationId: "organization-b", name: "B", handle: "b-universe", lightspeedUniverseId: universes.b },
    { organizationId: "personal-other", name: "Mine", handle: "mine", lightspeedUniverseId: universes.mine },
  ]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init); requests.push(request);
    const params = request.params as Record<string, any>;
    if (unreachable.has(request.operation)) throw new TypeError("fetch failed");
    const id = request.universe ?? params.vault ?? params.universeId ?? params.universe;
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    if (request.operation === "deployment/vaults/list") return Response.json({ vaults: sharedVaults.map(vault => ({ ...vault, displayName: null, universes: 0 })) });
    if (request.operation === "deployment/universes/create") {
      const prior = runtime.has(id);
      if (!prior) runtime.set(id, runtimeUniverse(params.handle));
      return Response.json({ created: !prior, universe: universeView(id) });
    }
    const universe = runtime.get(id);
    if (!universe) return problemResponse({ status: 404, kind: "notFound", detail: "universe not found" });
    switch (request.operation) {
      case "deployment/universes/read": case "deployment/universes/configuration/put": return Response.json({ universe: universeView(id) });
      case "deployment/universes/delete": runtime.delete(id); return Response.json({ universeId: id, state: "deleted" });
      case "vaults/list": return Response.json({ vaults: [{ vaultId: id, own: true, position: 0 }, ...universe.vaults.map((vault, index) => ({ ...vault, own: false, position: index + 1 }))] });
      case "deployment/universes/vaults/put": {
        const refused = refusal(request.operation, id); if (refused) return refused;
        universe.vaults = (params.vaults as string[]).map(vaultId => sharedVaults.find(vault => vault.vaultId === vaultId)!);
        return Response.json({ vaults: universe.vaults });
      }
      case "credentials/list": return Response.json({ credentials: [...universe.credentials.values()] });
      case "credentials/revoke": {
        const credential = universe.credentials.get(params.credentialId);
        if (!credential) return notFound("credential not found");
        credential.status = "revoked"; credential.hasSecret = false;
        return Response.json({ credential });
      }
      case "credentials/put": {
        const refused = refusal(request.operation, params.credentialId); if (refused) return refused;
        const { vault: _, ...settings } = params;
        const credential = { ...settings, vault: id, providerId: "static", providerKind: "staticToken", status: "active", hasSecret: universe.credentials.get(params.credentialId)?.hasSecret ?? false };
        universe.credentials.set(params.credentialId, credential);
        return Response.json({ credential, created: true });
      }
      case "models/defaults/read": return Response.json({ defaults: universe.defaults });
      case "models/defaults/put": {
        const refused = refusal(request.operation, params.slot); if (refused) return refused;
        Object.assign(universe.defaults, { [params.slot]: params.model, revision: universe.defaults.revision + 1 });
        return Response.json({ defaults: universe.defaults });
      }
      case "mcp/servers/list": return Response.json({ servers: [...universe.servers.values()] });
      case "mcp/servers/delete": {
        const server = universe.servers.get(params.serverId);
        if (!server) return notFound("server not found");
        universe.servers.delete(params.serverId);
        return Response.json({ server });
      }
      case "mcp/servers/put": {
        const refused = refusal(request.operation, params.server.serverId); if (refused) return refused;
        // As the runtime: a server that requires a credential is active only with one.
        if (["requiredBearer", "requiredOAuth"].includes(params.server.authPolicy?.type) && !params.server.credential && (params.server.status ?? "active") !== "needsAuthConfig") {
          return problemResponse({ status: 422, kind: "rejected", detail: `active MCP server requires a credential: ${params.server.serverId}` });
        }
        const server = { status: "active", ...params.server, revision: (universe.servers.get(params.server.serverId)?.revision ?? 0) + 1 };
        universe.servers.set(server.serverId, server);
        return Response.json({ server });
      }
      case "profiles/list": return Response.json({ profiles: [...universe.profiles.values()].map(({ profileId, revision }) => ({ profileId, revision, updatedAtMs: 1 })) });
      case "profiles/read": return universe.profiles.has(params.profileId) ? Response.json({ profile: universe.profiles.get(params.profileId) }) : notFound("profile not found");
      case "profiles/delete": {
        const profile = universe.profiles.get(params.profileId);
        if (!profile) return notFound("profile not found");
        universe.profiles.delete(params.profileId);
        return Response.json({ profile });
      }
      case "vfs/workspaces/read": {
        const workspace = universe.workspaces.get(params.workspaceId);
        return workspace ? Response.json({ workspace: { workspaceId: params.workspaceId, revision: workspace.revision, headSnapshotRef: workspace.head, displayName: workspace.displayName } }) : notFound("workspace not found");
      }
      case "vfs/workspaces/list": return Response.json({ workspaces: [...universe.workspaces].map(([workspaceId, workspace]) => ({ workspaceId, revision: workspace.revision, headSnapshotRef: workspace.head, displayName: workspace.displayName })) });
      case "vfs/workspaces/create": {
        if (universe.workspaces.has(params.workspaceId)) return problemResponse({ status: 409, kind: "conflict", detail: "workspace already exists" });
        universe.workspaces.set(params.workspaceId, { revision: 1, head: params.snapshotRef ?? "empty", displayName: params.displayName ?? null });
        return Response.json({ workspace: { workspaceId: params.workspaceId, revision: 1, headSnapshotRef: params.snapshotRef ?? "empty" } });
      }
      case "vfs/workspaces/update": {
        const workspace = universe.workspaces.get(params.workspaceId)!;
        if (workspace.revision !== params.expectedRevision) return problemResponse({ status: 409, kind: "conflict", detail: "revision conflict" });
        workspace.revision += 1; workspace.head = params.snapshotRef; workspace.displayName = params.displayName ?? workspace.displayName;
        return Response.json({ workspace: { workspaceId: params.workspaceId, revision: workspace.revision, headSnapshotRef: workspace.head } });
      }
      case "vfs/workspaces/delete": {
        if (!universe.workspaces.delete(params.workspaceId)) return notFound("workspace not found");
        return Response.json({ workspace: { workspaceId: params.workspaceId } });
      }
      case "vfs/snapshots/read": {
        const manifest = universe.snapshots.get(params.snapshotRef);
        if (!manifest) return notFound("snapshot not found");
        return Response.json({ manifest, snapshotRef: params.snapshotRef, files: manifest.totals.files, bytes: manifest.totals.bytes });
      }
      case "blobs/read": {
        const bytes = universe.bytes.get(params.blobRef);
        if (!bytes) return notFound("blob not found");
        const range = /^bytes=(\d+)-(\d+)$/.exec(request.headers.get("range") ?? "");
        const sent = range ? bytes.subarray(Number(range[1]), Number(range[2]) + 1) : bytes;
        return new Response(sent, { status: range ? 206 : 200, headers: { "content-length": String(sent.length) } });
      }
      case "blobs/upload": {
        const bytes = new Uint8Array(await new Response(init!.body as ConstructorParameters<typeof Response>[0]).arrayBuffer());
        if (templateBlobRef(bytes) !== params.blobRef) return problemResponse({ status: 400, kind: "invalidRequest", detail: "digest mismatch" });
        universe.blobs.add(params.blobRef); universe.bytes.set(params.blobRef, bytes);
        return Response.json({ blobRef: params.blobRef, bytes: bytes.length });
      }
      case "vfs/snapshots/commit": {
        const snapshotRef = `snapshot-${++snapshotCount}`;
        universe.snapshots.set(snapshotRef, params.manifest);
        return Response.json({ snapshotRef, files: params.manifest.totals.files, bytes: params.manifest.totals.bytes });
      }
      case "blobs/has": return Response.json({ blobs: params.blobRefs.map((blobRef: string) => ({ blobRef, exists: universe.blobs.has(blobRef) })) });
      case "blobs/put": return Response.json({ blobs: params.blobs.map(({ bytesBase64 }: { bytesBase64: string }) => {
        const bytes = Buffer.from(bytesBase64, "base64");
        universe.blobs.add(templateBlobRef(bytes));
        return { blobRef: templateBlobRef(bytes), bytes: bytes.length };
      }) });
      case "profiles/put": {
        const refused = refusal(request.operation, params.profile.profileId); if (refused) return refused;
        const profile = { ...params.profile, revision: (universe.profiles.get(params.profile.profileId)?.revision ?? 0) + 1 };
        universe.profiles.set(profile.profileId, profile);
        return Response.json({ profile });
      }
      default: throw new Error(`unexpected runtime call ${request.operation}`);
    }
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });

const tools = {
  displayName: "Analyst tools", description: "Warehouse and docs.", tags: ["mcp", "data"], metadata: { vendor: "internal" },
  credentials: [{ credentialId: "tracker-token", displayName: "Tracker", audience: "https://tracker.example.com" }],
  modelDefaults: { agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" } },
  mcpServers: [
    { serverId: "warehouse", serverUrl: "https://mcp.warehouse.example.com/mcp", defaultServerLabel: "warehouse", headers: { "x-api-key": { type: "credential", credentialId: "warehouse-key", vault: "analyst-keys" } } },
    { serverId: "docs", serverUrl: "https://docs.example.com/mcp", defaultServerLabel: "docs", authPolicy: { type: "requiredOAuth", resource: "https://docs.example.com/mcp" } },
  ],
  profiles: [{ profileId: "analyst", displayName: "Analyst", instructions: { type: "text", text: "Help analysts." } }],
};
const required = (organization?: string) => organization ? { scope: "organization", organization, mode: "required" } : { scope: "personalOrganizations", mode: "required" };

async function json<T = any>(response: Response): Promise<T> { return await response.json() as T; }
const putTemplate = (handle: string, body: Record<string, unknown>) => fixture.request(`/templates/${handle}`, "PUT", body);
const writes = (operation: string, universe?: string) => requests.filter(request => request.operation === operation && (universe === undefined || (request.universe ?? request.params.vault) === universe));
async function link(universeHandle: string, templateHandle = "tools") {
  const [row] = await fixture.db.select({ link: schema.universeTemplates }).from(schema.universeTemplates)
    .innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId))
    .innerJoin(schema.templates, eq(schema.templates.id, schema.universeTemplates.templateId))
    .where(and(eq(schema.universes.handle, universeHandle), eq(schema.templates.handle, templateHandle)));
  return row?.link;
}
async function owned(universeHandle: string) {
  const rows = await fixture.db.select({ row: schema.universeTemplateResources, template: schema.templates.handle }).from(schema.universeTemplateResources)
    .innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplateResources.universeId))
    .innerJoin(schema.templates, eq(schema.templates.id, schema.universeTemplateResources.templateId))
    .where(eq(schema.universes.handle, universeHandle));
  return rows.map(({ row, template }) => `${row.kind}:${row.resourceId}:${template}`).sort();
}
function outcomes(report: unknown) {
  return Object.fromEntries((report as { entries: Array<{ kind: string; resourceId: string; outcome: string }> }).entries.map(entry => [`${entry.kind}:${entry.resourceId}`, entry.outcome]));
}

it("lets only an unrestricted Platform Admin manage templates, and members read what reaches them", async () => {
  await fixture.asUser("owner");
  expect((await putTemplate("tools", { content: tools })).status).toBe(403);
  expect((await fixture.request("/templates")).status).toBe(403);
  fixture.setSubject({ ...userSubject("owner", true), credential: { kind: "personalKey", id: "key", restrictions: { organizationIds: ["organization-a"] } } });
  expect((await putTemplate("tools", { content: tools })).status).toBe(403);
  await fixture.asUser("owner", true);
  expect((await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }] })).status).toBe(200);
  expect((await json(await fixture.request("/templates?tag=data"))).templates).toMatchObject([{ handle: "tools", tags: ["mcp", "data"], entryCount: 5, linkCount: 0, rules: [{ scope: "organization", organizationHandle: "a", mode: "offered", takeOver: false }] }]);
  expect((await json(await fixture.request("/templates?tag=other"))).templates).toEqual([]);

  // A member of a universe it is offered to reads the document, without links.
  await fixture.asUser("viewer");
  const read = await json(await fixture.request("/templates/tools"));
  expect(read.links).toEqual([]);
  expect(read.template.content).toEqual(tools);
  expect((await json(await fixture.request("/universes/work/templates"))).templates).toMatchObject([{ handle: "tools", mode: "offered", linked: false, link: null }]);
  // What it declares, in apply order, so the universe can show what it adds before it is installed.
  expect((await json(await fixture.request("/universes/work/templates"))).templates[0].entries).toEqual([
    { kind: "credential", resourceId: "tracker-token" },
    { kind: "modelDefault", resourceId: "agentRun" },
    { kind: "mcpServer", resourceId: "warehouse" },
    { kind: "mcpServer", resourceId: "docs" },
    { kind: "profile", resourceId: "analyst" },
  ]);
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(403);
  expect((await fixture.request("/universes/work/templates/apply", "POST", {})).status).toBe(403);
  // Organization B's admin sees no universe it reaches.
  await fixture.asUser("other");
  expect((await fixture.request("/templates/tools")).status).toBe(404);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "template.put"))).toMatchObject([{ actorId: "owner", details: { handle: "tools", created: true } }]);
});

it("refuses an invalid document, a secret, an unknown organization, and rules for a template that does not exist", async () => {
  await fixture.asUser("owner", true);
  const secret = await putTemplate("tools", { content: { credentials: [{ credentialId: "token", secretFrom: { env: "TOKEN" } }] } });
  expect(secret.status).toBe(400);
  expect((await json(secret)).detail).toContain("never holds a secret");
  expect((await putTemplate("tools", { content: { mcpServers: [{ serverId: "x", serverUrl: "https://x", defaultServerLabel: "x", colour: 1 }] } })).status).toBe(400);
  expect((await putTemplate("Not A Handle", { content: {} })).status).toBe(400);
  expect((await putTemplate("tools", { content: {}, rules: [{ scope: "organization", organization: "nowhere", mode: "required" }] })).status).toBe(400);
  expect((await putTemplate("tools", { content: {}, rules: [{ scope: "deployment", mode: "offered", takeOver: true }] })).status).toBe(400);
  expect((await putTemplate("tools", { content: {}, rules: [{ scope: "deployment", mode: "required" }, { scope: "deployment", mode: "offered" }] })).status).toBe(400);
  expect((await putTemplate("tools", { rules: [] })).status).toBe(404);
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
});

it("links a required template to every universe its rules reach and applies it with an ownership record", async () => {
  await fixture.asUser("owner", true);
  const response = await putTemplate("tools", { content: tools, rules: [required(), required("a")] });
  expect(response.status).toBe(200);
  const body = await json(response);
  expect(body).toMatchObject({ created: true, truncated: false, universeCount: 3, template: { handle: "tools", contentHash: contentHash(tools), linkCount: 3, pendingCount: 3 } });
  expect(body.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["lab:added", "mine:added", "work:added"]);
  // Saving does not depend on the runtime.
  expect(requests.filter(request => request.operation !== "initialize")).toEqual([]);
  expect(await link("b-universe")).toBeUndefined();

  expect(await runTemplatePass(fixture.context)).toBe(3);
  for (const id of [universes.work, universes.lab, universes.mine]) {
    const universe = runtime.get(id)!;
    expect([...universe.servers.keys()]).toEqual(["warehouse", "docs"]);
    expect([...universe.profiles.keys()]).toEqual(["analyst"]);
    expect(universe.defaults.agentRun).toEqual(tools.modelDefaults.agentRun);
    expect(universe.credentials.get("tracker-token")).toMatchObject({ audience: "https://tracker.example.com", hasSecret: false });
  }
  expect(runtime.get(universes.b)!.servers.size).toBe(0);
  // No credential value is ever sent, and every write goes to the universe's own vault.
  expect(writes("credentials/put").map(request => `${request.params.vault}:${Object.hasOwn(request.params, "secret")}`).sort()).toEqual([universes.work, universes.lab, universes.mine].map(id => `${id}:false`).sort());
  // Writes carry the Platform's runtime token and no actor.
  expect(writes("mcp/servers/put").every(request => !request.headers.has("x-lightspeed-actor"))).toBe(true);
  const work = await link("work");
  expect(work).toMatchObject({ status: "applied", appliedHash: contentHash(tools), attempts: 0, nextAttemptAt: null });
  expect(outcomes(work!.report)).toEqual({ "credential:tracker-token": "created", "modelDefault:agentRun": "created", "mcpServer:warehouse": "created", "mcpServer:docs": "created", "profile:analyst": "created" });
  expect(await owned("work")).toEqual(["credential:tracker-token:tools", "mcpServer:docs:tools", "mcpServer:warehouse:tools", "modelDefault:agentRun:tools", "profile:analyst:tools"]);
  const [row] = await fixture.db.select().from(schema.universeTemplateResources).where(eq(schema.universeTemplateResources.resourceId, "warehouse")).limit(1);
  expect(row).toMatchObject({ revision: 1, path: "" });
  expect(row!.entryHash).toMatch(/^[0-9a-f]{64}$/);

  // Nothing more to do: the loop picks nothing up.
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(0);
  expect(requests).toEqual([]);
  // A Platform Admin reads every link.
  const read = await json(await fixture.request("/templates/tools"));
  expect(read.links.map((entry: { universeHandle: string; status: string; upToDate: boolean; mode: string }) => [entry.universeHandle, entry.status, entry.upToDate, entry.mode])).toEqual([["lab", "applied", true, "required"], ["mine", "applied", true, "required"], ["work", "applied", true, "required"]]);
});

it("applies a changed template again: unchanged entries are left alone, a local edit is replaced and reported, a dropped entry is removed", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  // Someone edits the warehouse server in Work by hand.
  const work = runtime.get(universes.work)!;
  work.servers.set("warehouse", { ...work.servers.get("warehouse")!, serverUrl: "https://edited.example.com/mcp", revision: 2 });
  // And renames the tracker token there.
  const declared = work.credentials.get("tracker-token")!.displayName;
  work.credentials.get("tracker-token")!.displayName = "Renamed by hand";

  const changed = { ...tools, mcpServers: [tools.mcpServers[0]!], profiles: [{ ...tools.profiles[0]!, instructions: { type: "text", text: "Help analysts, briefly." } }] };
  const response = await json(await putTemplate("tools", { content: changed }));
  expect(response.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["lab:kept", "work:kept"]);
  expect((await link("work"))!.status).toBe("pending");
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(2);
  expect(writes("mcp/servers/put", universes.work).map(request => request.params.server.serverId)).toEqual(["warehouse"]);
  expect(writes("mcp/servers/put", universes.lab)).toEqual([]);
  expect(writes("profiles/put").length).toBe(2);
  expect(writes("models/defaults/put")).toEqual([]);
  // A credential has no revision and is written each time; in Lab it changes nothing.
  expect(writes("credentials/put").length).toBe(2);
  expect(work.servers.get("warehouse")!.serverUrl).toBe(tools.mcpServers[0]!.serverUrl);
  const report = (await link("work"))!.report as { entries: Array<{ resourceId: string; outcome: string; message?: string }> };
  expect(outcomes(report)).toEqual({ "credential:tracker-token": "updated", "modelDefault:agentRun": "unchanged", "mcpServer:warehouse": "updated", "profile:analyst": "updated", "mcpServer:docs": "removed" });
  expect(report.entries.find(entry => entry.resourceId === "warehouse")!.message).toContain("changed outside the Platform");
  expect(report.entries.find(entry => entry.resourceId === "tracker-token")!.message).toContain("changed outside the Platform");
  expect(work.credentials.get("tracker-token")!.displayName).toBe(declared);
  // Lab's credential was not edited: written again, unchanged, with nothing to report.
  const lab = (await link("lab"))!.report as { entries: Array<{ resourceId: string; outcome: string; message?: string }> };
  expect(lab.entries.find(entry => entry.resourceId === "tracker-token")).toMatchObject({ outcome: "unchanged" });
  expect(lab.entries.find(entry => entry.resourceId === "tracker-token")!.message).toBeUndefined();
  expect(report.entries.find(entry => entry.resourceId === "analyst")!.message).toBeUndefined();
  // The dropped server is removed, after the profiles were written without it.
  expect(work.servers.has("docs")).toBe(false);
  expect(runtime.get(universes.lab)!.servers.has("docs")).toBe(false);
  expect(writes("mcp/servers/delete", universes.work)).toHaveLength(1);
  expect(requests.findIndex(request => request.operation === "mcp/servers/delete" && request.universe === universes.work)).toBeGreaterThan(requests.findIndex(request => request.operation === "profiles/put" && request.universe === universes.work));
  expect(await owned("work")).not.toContain("mcpServer:docs:tools");
});

it("skips an id held by a resource or another template, and takes over only an unowned resource when the rule says so", async () => {
  const work = runtime.get(universes.work)!;
  work.servers.set("warehouse", { serverId: "warehouse", serverUrl: "https://hand-made.example.com", defaultServerLabel: "warehouse", status: "active", revision: 7 });
  work.defaults.agentRun = { providerId: "openai", apiKind: "openai:responses", model: "chosen" };
  await fixture.asUser("owner", true);
  await putTemplate("first", { content: { profiles: [{ profileId: "analyst" }] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  await putTemplate("tools", { content: tools, rules: [{ scope: "deployment", mode: "required" }] });
  await runTemplatePass(fixture.context);
  const report = (await link("work"))!.report as { entries: Array<{ resourceId: string; outcome: string; heldByTemplate?: string | null; message?: string }> };
  expect(outcomes(report)).toMatchObject({ "mcpServer:warehouse": "skipped", "modelDefault:agentRun": "skipped", "profile:analyst": "skipped", "mcpServer:docs": "created" });
  expect(report.entries.find(entry => entry.resourceId === "warehouse")).toMatchObject({ heldByTemplate: null, message: "An existing MCP server that no template owns has this id." });
  expect(report.entries.find(entry => entry.resourceId === "analyst")).toMatchObject({ heldByTemplate: "first", message: "The template first owns this id." });
  expect((await link("work"))!.status).toBe("incomplete");
  expect(work.servers.get("warehouse")!.serverUrl).toBe("https://hand-made.example.com");
  // An incomplete link that is up to date is not retried by the loop.
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(0);

  // Takeover replaces the hand-made server and the chosen model, never the other template's profile.
  const retaken = await json(await putTemplate("tools", { rules: [{ scope: "deployment", mode: "required", takeOver: true }] }));
  expect(retaken.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["b-universe:kept", "lab:kept", "mine:kept", "work:kept"]);
  expect(await runTemplatePass(fixture.context)).toBe(4);
  expect((await json(await fixture.request("/universes/work/templates"))).templates.find((entry: { handle: string }) => entry.handle === "tools")).toMatchObject({ takeOver: true, link: { status: "incomplete" } });
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "mcpServer:warehouse": "takenOver", "modelDefault:agentRun": "takenOver", "profile:analyst": "skipped" });
  expect(work.servers.get("warehouse")!.serverUrl).toBe(tools.mcpServers[0]!.serverUrl);
  expect(work.defaults.agentRun).toEqual(tools.modelDefaults.agentRun);
  expect(await owned("work")).toEqual(expect.arrayContaining(["mcpServer:warehouse:tools", "modelDefault:agentRun:tools", "profile:analyst:first"]));
});

it("uninstalls a link when a rule no longer reaches the universe or the template is deleted, removing what it manages in reverse order", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a"), required()] });
  await runTemplatePass(fixture.context);
  const mine = runtime.get(universes.mine)!;
  // A local server in Mine uses the template's credential.
  mine.servers.set("local", { serverId: "local", serverUrl: "https://local.example.com", defaultServerLabel: "local", headers: { "x-key": { type: "credential", credentialId: "tracker-token" } }, revision: 1 });
  const planned = await json(await putTemplate("tools", { rules: [required("a")], dryRun: true }));
  // A dry run also lists the universes the change keeps.
  const removed = planned.changes.filter((change: { link: string }) => change.link !== "kept");
  expect(removed).toMatchObject([{ handle: "mine", link: "removed", dependents: [{ kind: "mcpServer", resourceId: "local", dependsOn: { kind: "credential", resourceId: "tracker-token" } }] }]);
  expect(removed[0].entries.map((entry: { kind: string; action: string }) => `${entry.kind}:${entry.action}`)).toEqual(["profile:remove", "mcpServer:remove", "mcpServer:remove", "modelDefault:remove", "credential:remove"]);

  const narrowed = await json(await putTemplate("tools", { rules: [required("a")] }));
  expect(narrowed.changes).toMatchObject([{ handle: "mine", link: "removed", entries: [] }]);
  expect(await link("mine")).toMatchObject({ status: "removing" });
  // Until removed, the resources stay managed.
  expect(await owned("mine")).toHaveLength(5);
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(1);
  expect(await link("mine")).toBeUndefined();
  expect(await owned("mine")).toEqual([]);
  expect([...mine.servers.keys()]).toEqual(["local"]);
  expect(mine.profiles.size).toBe(0);
  expect(mine.defaults.agentRun).toBeNull();
  expect(mine.credentials.get("tracker-token")).toMatchObject({ status: "revoked" });
  // Profiles first, credentials last: what uses a resource goes before it.
  expect(requests.map(request => request.operation).filter(operation => /delete|revoke|defaults\/put/.test(operation))).toEqual(["profiles/delete", "mcp/servers/delete", "mcp/servers/delete", "models/defaults/put", "credentials/revoke"]);

  const planDelete = await json(await fixture.request("/templates/tools", "DELETE", { dryRun: true }));
  expect(planDelete.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["lab:removed", "work:removed"]);
  expect(planDelete.changes[0].entries).toHaveLength(5);
  expect(planDelete.changes[0].entries.every((entry: { action: string }) => entry.action === "remove")).toBe(true);
  expect(await fixture.db.select().from(schema.templates)).toHaveLength(1);
  const deleted = await fixture.request("/templates/tools", "DELETE");
  expect(deleted.status).toBe(200);
  // Deleted at once for every reader, and its handle is free; removed in the background.
  const [row] = await fixture.db.select().from(schema.templates);
  expect(row!.deletedAt).not.toBeNull();
  expect((await fixture.request("/templates/tools")).status).toBe(404);
  expect((await json(await fixture.request("/templates"))).templates).toEqual([]);
  expect(await fixture.db.select().from(schema.templateRules)).toEqual([]);
  expect((await fixture.db.select().from(schema.universeTemplates)).map(link => link.status)).toEqual(["removing", "removing"]);
  expect(await runTemplatePass(fixture.context)).toBe(2);
  expect(await fixture.db.select().from(schema.universeTemplates)).toEqual([]);
  expect(await fixture.db.select().from(schema.universeTemplateResources)).toEqual([]);
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(0);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "template.delete"))).toMatchObject([{ details: { handle: "tools", universes: "lab, work" } }]);
});

it("unlinks instead when the change asks: the resources stay as local copies and nothing is removed", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a"), required()] });
  await runTemplatePass(fixture.context);
  const narrowed = await json(await putTemplate("tools", { rules: [required("a")], unlink: true }));
  expect(narrowed.changes).toMatchObject([{ handle: "mine", link: "unlinked", entries: [] }]);
  expect(await link("mine")).toBeUndefined();
  expect(await owned("mine")).toEqual([]);
  expect(runtime.get(universes.mine)!.servers.size).toBe(2);

  const planned = await json(await fixture.request("/templates/tools", "DELETE", { dryRun: true, unlink: true }));
  expect(planned.changes.map((change: { handle: string; link: string; entries: unknown[] }) => `${change.handle}:${change.link}:${change.entries.length}`)).toEqual(["lab:unlinked:0", "work:unlinked:0"]);
  expect((await fixture.request("/templates/tools", "DELETE", { unlink: true })).status).toBe(200);
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
  expect(await fixture.db.select().from(schema.universeTemplateResources)).toEqual([]);
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(0);
  expect(runtime.get(universes.work)!.servers.size).toBe(2);
  // A new template can take the handle at once.
  expect((await putTemplate("tools", { content: { profiles: [{ profileId: "p" }] } })).status).toBe(200);
});

it("keeps an MCP server's sign-in and a credential's value when it applies again", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  const work = runtime.get(universes.work)!;
  // A member signs in to the docs server and sets the tracker token.
  const signedIn = { type: "credential", credentialId: "mcp-oauth-docs", vault: universes.work };
  work.servers.set("docs", { ...work.servers.get("docs")!, credential: signedIn, status: "active", revision: 2 });
  work.credentials.get("tracker-token")!.hasSecret = true;

  await putTemplate("tools", { content: { ...tools, description: "Changed text alone changes nothing." } });
  expect(await runTemplatePass(fixture.context)).toBe(0);
  await putTemplate("tools", { content: { ...tools, profiles: [{ profileId: "analyst", displayName: "Analyst 2" }] } });
  requests = [];
  await runTemplatePass(fixture.context);
  const put = writes("mcp/servers/put", universes.work).find(request => request.params.server.serverId === "docs");
  expect(put!.params.server).toMatchObject({ credential: signedIn, status: "active" });
  expect(work.servers.get("docs")!.credential).toEqual(signedIn);
  expect(work.credentials.get("tracker-token")!.hasSecret).toBe(true);
  expect(writes("credentials/put").every(request => !Object.hasOwn(request.params, "secret"))).toBe(true);
  const report = (await link("work"))!.report as { entries: Array<{ resourceId: string; message?: string }> };
  expect(report.entries.find(entry => entry.resourceId === "docs")!.message).toBeUndefined();
});

it("leaves a link pending with a growing delay when the runtime cannot be reached, and incomplete when it refuses an entry", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  unreachable.add("mcp/servers/put");
  expect(await runTemplatePass(fixture.context)).toBe(2);
  const pending = (await link("work"))!;
  expect(pending).toMatchObject({ status: "pending", attempts: 1, appliedHash: null });
  expect(pending.nextAttemptAt!.getTime() - Date.now()).toBeGreaterThan(20_000);
  expect((pending.report as { error: string }).error).toContain("could not be reached");
  // Written entries are recorded; the claim of the interrupted one is kept for the retry.
  expect(outcomes(pending.report)).toEqual({ "credential:tracker-token": "created", "modelDefault:agentRun": "created" });
  expect(await owned("work")).toContain("mcpServer:warehouse:tools");
  expect(await runTemplatePass(fixture.context)).toBe(0);

  unreachable.clear();
  refusals.set("profiles/put:analyst", "invalidRequest");
  await fixture.db.update(schema.universeTemplates).set({ nextAttemptAt: new Date(Date.now() - 1000) });
  expect(await runTemplatePass(fixture.context)).toBe(2);
  const incomplete = (await link("work"))!;
  expect(incomplete).toMatchObject({ status: "incomplete", attempts: 0, nextAttemptAt: null, appliedHash: contentHash(tools) });
  // The claim left by the interrupted apply is completed: the server is created.
  expect(outcomes(incomplete.report)).toEqual({ "credential:tracker-token": "unchanged", "modelDefault:agentRun": "unchanged", "mcpServer:warehouse": "created", "mcpServer:docs": "created", "profile:analyst": "failed" });
  expect((incomplete.report as { entries: Array<{ resourceId: string; message?: string }> }).entries.find(entry => entry.resourceId === "analyst")!.message).toBe("analyst refused: invalidRequest");
  // The refused entry's claim goes; it is not retried until the template changes or someone applies again.
  expect(await owned("work")).not.toContain("profile:analyst:tools");
  expect(await runTemplatePass(fixture.context)).toBe(0);
  error.mockRestore();
});

it("applies the templates a new universe requires as part of creating it, and creates it when the runtime refuses an entry", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "deployment", mode: "required" }] });
  refusals.set("profiles/put:analyst", "forbidden");
  await fixture.db.update(schema.organization).set({ universeQuota: 5 }).where(eq(schema.organization.id, "organization-a"));
  await fixture.asUser("creator");
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: created, name: "New" });
  expect(response.status).toBe(200);
  const universe = runtime.get(created)!;
  expect([...universe.servers.keys()]).toEqual(["warehouse", "docs"]);
  expect(universe.profiles.size).toBe(0);
  const [row] = await fixture.db.select().from(schema.universeTemplates).innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId)).where(eq(schema.universes.lightspeedUniverseId, created));
  expect(row!.universe_templates.status).toBe("incomplete");
});

it("creates a universe when the runtime cannot take its templates, leaving them pending", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "deployment", mode: "required" }] });
  unreachable.add("credentials/list");
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  await fixture.db.update(schema.organization).set({ universeQuota: 5 }).where(eq(schema.organization.id, "organization-a"));
  await fixture.asUser("creator");
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: created, name: "New" })).status).toBe(200);
  const [row] = await fixture.db.select().from(schema.universeTemplates).innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId)).where(eq(schema.universes.lightspeedUniverseId, created));
  expect(row!.universe_templates).toMatchObject({ status: "pending", attempts: 1 });
  error.mockRestore();
});

it("plans a change in a dry run without writing anything", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  runtime.get(universes.mine)!.servers.set("warehouse", { serverId: "warehouse", serverUrl: "https://x", defaultServerLabel: "w", revision: 1 });
  requests = [];
  const before = await fixture.db.select().from(schema.templates);
  const changed = { ...tools, mcpServers: [{ ...tools.mcpServers[0]!, allowedTools: ["run_query"] }] };
  const response = await putTemplate("tools", { content: changed, rules: [required("a"), required()], dryRun: true });
  expect(response.status).toBe(200);
  const plan = await json(response);
  expect(plan).toMatchObject({ created: false, truncated: false, universeCount: 3, template: { contentHash: contentHash(changed) } });
  const byHandle = Object.fromEntries(plan.changes.map((change: { handle: string }) => [change.handle, change]));
  expect(byHandle.mine).toMatchObject({ link: "added", missingVaults: ["analyst-keys"] });
  expect(byHandle.mine.entries.map((entry: { resourceId: string; action: string }) => `${entry.resourceId}:${entry.action}`)).toEqual(["tracker-token:create", "agentRun:create", "warehouse:skip", "analyst:create"]);
  expect(byHandle.work).toMatchObject({ link: "kept", missingVaults: [] });
  expect(byHandle.work.entries.map((entry: { resourceId: string; action: string }) => `${entry.resourceId}:${entry.action}`)).toEqual(["tracker-token:unchanged", "agentRun:unchanged", "warehouse:update", "analyst:unchanged", "docs:remove"]);
  expect(requests.filter(request => request.operation.endsWith("/put"))).toEqual([]);
  expect(await fixture.db.select().from(schema.templates)).toEqual(before);
  expect(await fixture.db.select().from(schema.templateRules)).toHaveLength(1);
  expect(await link("mine")).toBeUndefined();
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "template.put"))).toHaveLength(1);

  // A dry run that would create names no template id and stores nothing.
  const creation = await json(await putTemplate("fresh", { content: { profiles: [{ profileId: "p" }] }, rules: [required()], dryRun: true }));
  expect(creation).toMatchObject({ template: null, created: true, changes: [{ handle: "mine", link: "added", templateId: null, templateHandle: "fresh", entries: [{ resourceId: "p", action: "create" }] }] });
  expect(await fixture.db.select().from(schema.templates).where(eq(schema.templates.handle, "fresh"))).toEqual([]);
});

it("lets a universe's Owner install offered templates with takeover after seeing the plan, apply them now and uninstall or unlink them", async () => {
  runtime.get(universes.work)!.profiles.set("analyst", { profileId: "analyst", revision: 4 });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  await putTemplate("base", { content: { profiles: [{ profileId: "base" }] }, rules: [required("a")] });
  await putTemplate("elsewhere", { content: { profiles: [{ profileId: "x" }] }, rules: [{ scope: "organization", organization: "b", mode: "offered" }] });
  await fixture.asUser("owner");

  expect((await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "base" }] }))).detail).toBe("base is required for work and always installed.");
  expect((await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "elsewhere" }] }))).detail).toBe("elsewhere is not offered to work.");
  const plan = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools", takeOver: true }], dryRun: true }));
  expect(plan.changes).toMatchObject([{ handle: "work", templateHandle: "tools", link: "added" }]);
  expect(plan.changes[0].entries.find((entry: { resourceId: string }) => entry.resourceId === "analyst")).toEqual({ kind: "profile", resourceId: "analyst", action: "takeOver" });
  expect(await fixture.db.select().from(schema.universeTemplateChoices)).toEqual([]);

  const linked = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools", takeOver: true }] }));
  expect(linked.templates.map((entry: { handle: string; mode: string; linked: boolean; takeOver: boolean }) => [entry.handle, entry.mode, entry.linked, entry.takeOver])).toEqual([["base", "required", true, false], ["tools", "offered", true, true]]);
  expect(linked.templates[1].link).toMatchObject({ status: "pending", mode: "offered" });
  const applied = await json(await fixture.request("/universes/work/templates/apply", "POST", { template: "tools" }));
  expect(applied.templates.find((entry: { handle: string }) => entry.handle === "tools").link).toMatchObject({ status: "applied", upToDate: true });
  expect(runtime.get(universes.work)!.profiles.get("analyst")!.instructions).toEqual(tools.profiles[0]!.instructions);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "universe.templates.apply"))).toMatchObject([{ actorId: "owner", details: { templates: "tools" } }]);

  // A viewer sees links, their status and the owned resources.
  await fixture.asUser("viewer");
  const read = await json(await fixture.request("/universes/work/templates"));
  expect(read.resources).toContainEqual({ kind: "mcpServer", resourceId: "warehouse", owner: "template", templateId: expect.any(String), templateHandle: "tools", templateDisplayName: "Analyst tools" });

  await fixture.asUser("owner");
  // Only a template the universe chose can be unlinked.
  expect((await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }], unlink: ["base"] }))).detail).toBe("base is not installed by work's choice, so it cannot be unlinked.");
  const planned = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [], dryRun: true }));
  expect(planned.changes).toMatchObject([{ templateHandle: "tools", link: "removed" }]);
  expect(planned.changes[0].entries).toHaveLength(5);
  const unlinked = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [], unlink: ["tools"] }));
  expect(unlinked.changes).toMatchObject([{ templateHandle: "tools", link: "unlinked" }]);
  expect(await owned("work")).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(2);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "universe.templates.put"))).toHaveLength(2);

  // Installed again and uninstalled: what it manages goes.
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools", takeOver: true }] })).status).toBe(200);
  await runTemplatePass(fixture.context);
  const uninstalled = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [] }));
  expect(uninstalled.changes).toMatchObject([{ templateHandle: "tools", link: "removed" }]);
  expect(uninstalled.templates.find((entry: { handle: string }) => entry.handle === "tools")).toMatchObject({ linked: false, link: { status: "removing" } });
  await runTemplatePass(fixture.context);
  expect(await owned("work")).toEqual(["profile:base:base"]);
  expect(runtime.get(universes.work)!.servers.size).toBe(0);
  expect([...runtime.get(universes.work)!.profiles.keys()]).toEqual(["base"]);
});

it("sets every link of a template to be applied again, and a repaired universe's links too", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(await json(await fixture.request("/templates/tools/apply", "POST", {}))).toEqual({ links: 2 });
  expect((await link("work"))!.status).toBe("pending");
  await runTemplatePass(fixture.context);
  // The runtime lost Lab; its repair recreates it empty and the templates write it again.
  runtime.delete(universes.lab);
  const [lab] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.handle, "lab"));
  expect((await fixture.request(`/api/ui/universes/${lab!.id}/engine`, "POST")).status).toBe(200);
  expect((await link("lab"))!.status).toBe("pending");
  expect(await owned("lab")).toHaveLength(5);
  await runTemplatePass(fixture.context);
  expect(outcomes((await link("lab"))!.report)).toMatchObject({ "mcpServer:warehouse": "created", "profile:analyst": "created" });
  expect(runtime.get(universes.lab)!.servers.size).toBe(2);
});

it(`refuses a rule that would install more than ${MAX_UNIVERSE_TEMPLATES} templates in a universe, naming it`, async () => {
  await fixture.asUser("owner", true);
  for (let index = 0; index < MAX_UNIVERSE_TEMPLATES; index++) {
    const [template] = await fixture.db.insert(schema.templates).values({ handle: `t-${index}`, contentHash: contentHash({}) }).returning();
    await fixture.db.insert(schema.templateRules).values({ templateId: template!.id, scope: "personalOrganizations", mode: "required" });
  }
  const response = await putTemplate("tools", { content: tools, rules: [{ scope: "deployment", mode: "required" }] });
  expect(response.status).toBe(409);
  expect((await json(response)).detail).toBe(`This would install more than ${MAX_UNIVERSE_TEMPLATES} templates in mine; a universe has at most ${MAX_UNIVERSE_TEMPLATES} installed.`);
  expect(await fixture.db.select().from(schema.templates).where(eq(schema.templates.handle, "tools"))).toEqual([]);
});

it("links an adopted universe as the rules say, and its existing resources keep their ids unless the rule takes over", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "deployment", mode: "required" }] });
  const adopted = runtimeUniverse("adopted");
  adopted.servers.set("warehouse", { serverId: "warehouse", serverUrl: "https://hand-made.example.com", defaultServerLabel: "warehouse", revision: 3 });
  runtime.set(created, adopted);
  const response = await fixture.request("/organizations/organization-b/universes/adopt", "POST", { lightspeedUniverseId: created, name: "Adopted", initialOwner: { kind: "user", id: "other" } });
  expect(response.status).toBe(200);
  expect((await link("adopted"))!.status).toBe("pending");
  await runTemplatePass(fixture.context);
  expect(outcomes((await link("adopted"))!.report)).toMatchObject({ "mcpServer:warehouse": "skipped", "mcpServer:docs": "created" });
  expect(adopted.servers.get("warehouse")!.serverUrl).toBe("https://hand-made.example.com");
});

it("reads the runtime for a dry run's plan only after its transaction ends, so the link lock is never held meanwhile", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  let open = 0;
  const transaction = fixture.db.transaction.bind(fixture.db);
  const spy = vi.spyOn(fixture.db, "transaction").mockImplementation((async (...args: Parameters<typeof transaction>) => {
    open++;
    try { return await transaction(...args); } finally { open--; }
  }) as typeof transaction);
  const openAtRead: number[] = [];
  const runtimeFetch = globalThis.fetch;
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    if (decodeHttpRequest(url, init).operation === "credentials/list") openAtRead.push(open);
    return runtimeFetch(url, init);
  }));

  const plan = await json(await putTemplate("tools", { content: tools, rules: [required("a")], dryRun: true }));
  expect(plan.changes.map((change: { handle: string; entries: unknown[] }) => [change.handle, change.entries.length])).toEqual([["lab", 5], ["work", 5]]);
  await fixture.asUser("owner");
  const choice = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }], dryRun: true }));
  expect(choice.changes[0].entries).toHaveLength(5);
  expect(openAtRead).toEqual([0, 0, 0]);
  spy.mockRestore();
});

it("uninstalls an Owner's link when its template stops being offered, and does not bring it back when offered again", async () => {
  const offered = { scope: "organization", organization: "a", mode: "offered" };
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [offered] });
  await fixture.asUser("owner");
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools", takeOver: true }] })).status).toBe(200);
  await runTemplatePass(fixture.context);
  expect((await link("work"))!.status).toBe("applied");
  expect(await owned("work")).toHaveLength(5);

  await fixture.asUser("owner", true);
  const narrowed = await json(await putTemplate("tools", { rules: [{ ...offered, organization: "b" }] }));
  expect(narrowed.changes).toMatchObject([{ handle: "work", link: "removed" }]);
  expect(await fixture.db.select().from(schema.universeTemplateChoices)).toEqual([]);
  expect(await link("work")).toMatchObject({ status: "removing" });
  await runTemplatePass(fixture.context);
  expect(await link("work")).toBeUndefined();
  expect(await owned("work")).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(0);

  await putTemplate("tools", { rules: [offered] });
  expect(await link("work")).toBeUndefined();
  const read = await json(await fixture.request("/universes/work/templates"));
  expect(read.templates).toMatchObject([{ handle: "tools", mode: "offered", linked: false, takeOver: false, link: null }]);
});

it("leaves a new universe's template pending and due at once when its apply reaches the time limit", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  const runtimeFetch = globalThis.fetch;
  // The runtime answers reads only after far longer than the time limit.
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    if (decodeHttpRequest(url, init).operation === "credentials/list") {
      await new Promise((resolve, reject) => {
        const timer = setTimeout(resolve, 20_000);
        init?.signal?.addEventListener("abort", () => { clearTimeout(timer); reject(init.signal!.reason); });
      });
    }
    return runtimeFetch(url, init);
  }));
  const [lab] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.handle, "lab"));
  await applyNewUniverseTemplates(fixture.context, lab!.id, 300);
  const pending = (await link("lab"))!;
  expect(pending).toMatchObject({ status: "pending", attempts: 0, nextAttemptAt: null });
  expect((pending.report as { error: string }).error).toContain("time limit");

  vi.stubGlobal("fetch", runtimeFetch);
  await runTemplatePass(fixture.context);
  expect((await link("lab"))!.status).toBe("applied");
});

/// Run `during` once, inside the first runtime write of `operation` to `universe`.
function duringWrite(operation: string, universe: string, during: () => Promise<void>) {
  const runtimeFetch = globalThis.fetch;
  let done = false;
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init);
    if (!done && request.operation === operation && (request.universe ?? request.params.vault) === universe) { done = true; await during(); }
    return runtimeFetch(url, init);
  }));
}

it("leaves a link pending when its takeover changes while an apply is under way, and applies it again under the new setting", async () => {
  const work = runtime.get(universes.work)!;
  work.servers.set("warehouse", { serverId: "warehouse", serverUrl: "https://hand-made.example.com", defaultServerLabel: "warehouse", status: "active", revision: 7 });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  // While the apply to Work writes, the Admin lets the rule take over.
  duringWrite("credentials/put", universes.work, async () => {
    expect((await putTemplate("tools", { rules: [{ ...required("a"), takeOver: true }] })).status).toBe(200);
  });
  await runTemplatePass(fixture.context);
  // The apply read the rule without takeover: it skipped the warehouse and must not settle the link.
  expect((await link("work"))!.status).toBe("pending");
  expect(work.servers.get("warehouse")!.serverUrl).toBe("https://hand-made.example.com");

  await runTemplatePass(fixture.context);
  expect((await link("work"))!.status).toBe("applied");
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "mcpServer:warehouse": "takenOver" });
  expect(work.servers.get("warehouse")!.serverUrl).toBe(tools.mcpServers[0]!.serverUrl);
});

it("does not settle a link that was uninstalled and installed again while an apply was under way, and installs it over what is left", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  await fixture.asUser("owner");
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(200);
  // While the apply writes, the Owner uninstalls the template and installs it again.
  duringWrite("credentials/put", universes.work, async () => {
    expect((await fixture.request("/universes/work/templates", "PUT", { templates: [] })).status).toBe(200);
    expect((await link("work"))!.status).toBe("removing");
    expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(200);
  });
  await runTemplatePass(fixture.context);
  // The apply started before both changes: it does not settle the link.
  expect((await link("work"))!).toMatchObject({ status: "pending", appliedHash: null });

  // The link kept its ownership rows, so the next apply finds its own resources.
  await runTemplatePass(fixture.context);
  expect((await link("work"))!.status).toBe("applied");
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "mcpServer:warehouse": "unchanged", "profile:analyst": "unchanged" });
  expect(runtime.get(universes.work)!.servers.size).toBe(2);
});

it("takes locks in one order: the template and the universe, then the link, then its ownership rows", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  // Every statement run in a transaction, in order.
  const statements: string[] = [];
  const session = (fixture.db as unknown as { session: { options: { logger?: unknown } } }).session;
  session.options.logger = { logQuery: (query: string) => statements.push(query) };

  await runTemplatePass(fixture.context);
  const linkLocks = statements.flatMap((statement, index) => /from "universe_templates" where .* for update$/.test(statement) ? [index] : []);
  // Two transactions per apply, for Work and Lab.
  expect(linkLocks).toHaveLength(4);
  for (const index of linkLocks) {
    expect(statements[index - 2]).toMatch(/from "templates" where .* for key share$/);
    expect(statements[index - 1]).toMatch(/from "universes" where .* for key share$/);
  }

  // A change ends links before their ownership rows, and holds the template
  // only against key changes, which an apply's claims wait for.
  statements.length = 0;
  await putTemplate("tools", { content: { ...tools, profiles: [] }, rules: [required("b")], unlink: true });
  expect(statements.find(statement => /from "templates" where .* for /.test(statement))).toMatch(/for no key update$/);
  const endLink = statements.findIndex(statement => statement.startsWith('delete from "universe_templates"'));
  const endRows = statements.findIndex(statement => statement.startsWith('delete from "universe_template_resources"'));
  expect(endLink).toBeGreaterThanOrEqual(0);
  expect(endLink).toBeLessThan(endRows);

  // An Owner's choice holds the universe before it touches choices and links.
  await putTemplate("tools", { rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  await fixture.asUser("owner");
  statements.length = 0;
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(200);
  const holdUniverse = statements.findIndex(statement => /from "universes" where .* for key share$/.test(statement));
  expect(holdUniverse).toBeGreaterThanOrEqual(0);
  expect(holdUniverse).toBeLessThan(statements.findIndex(statement => statement.startsWith('delete from "universe_template_choices"')));
  session.options.logger = undefined;
});

it("deletes with no body, as a Node server hands the request over: an empty body stream", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  // A Node server gives every request but GET and HEAD a body stream, empty when nothing was sent.
  const empty = (method: string, path: string, text = "") => fixture.send(new Request(`http://platform.test/api/v1/platform${path}`, {
    method, headers: { "content-type": "application/json" }, body: new ReadableStream({ start(controller) { if (text) controller.enqueue(new TextEncoder().encode(text)); controller.close(); } }), duplex: "half",
  } as RequestInit));
  const dry = await empty("DELETE", "/templates/tools", JSON.stringify({ dryRun: true }));
  expect(dry.status).toBe(200);
  expect((await json(dry)).changes).toHaveLength(2);
  expect((await empty("DELETE", "/templates/tools")).status).toBe(200);
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
  // A PUT replaces something and still needs its JSON object.
  expect((await empty("PUT", "/templates/tools")).status).toBe(400);
});

it("applies without a body, as clients send a POST whose only input is in its path", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  const bare = (path: string) => fixture.send(new Request(`http://platform.test/api/v1/platform${path}`, { method: "POST" }));
  const all = await bare("/templates/tools/apply");
  expect(all.status).toBe(200);
  expect((await json(all)).links).toBeGreaterThan(0);
  const universe = await bare(`/universes/${universes.work}/templates/apply`);
  expect(universe.status).toBe(200);
  expect((await json(universe)).templates.map((entry: { handle: string }) => entry.handle)).toContain("tools");
});

it("shows a member only the rules that reach their universes, and not who wrote the template", async () => {
  await fixture.asUser("owner", true);
  const rules = [{ scope: "organization", organization: "a", mode: "offered" }, required("b"), { scope: "organization", organization: "personal-other", mode: "required" }];
  // An Admin sees who last wrote it by name, not by actor id, as the write answers and as reads do.
  await fixture.db.update(schema.user).set({ name: "Olga Owner" }).where(eq(schema.user.id, "owner"));
  const put = await putTemplate("tools", { content: tools, rules });
  expect(put.status).toBe(200);
  expect((await json(put)).template.updatedBy).toBe("Olga Owner");
  const admin = await json(await fixture.request("/templates/tools"));
  expect(admin.template.rules.map((rule: { organizationHandle: string }) => rule.organizationHandle)).toEqual(["a", "b", "personal-other"]);
  expect(admin.template.updatedBy).toBe("Olga Owner");
  const listed = await json(await fixture.request("/templates"));
  expect(listed.templates.find((template: { handle: string }) => template.handle === "tools").updatedBy).toBe("Olga Owner");

  // A Viewer of Work, in organization A, learns nothing of B or the personal organization.
  await fixture.asUser("viewer");
  const member = await json(await fixture.request("/templates/tools"));
  expect(member.template.rules).toEqual([{ scope: "organization", organizationId: "organization-a", organizationHandle: "a", mode: "offered", takeOver: false, starter: false }]);
  expect(member.template.updatedBy).toBeNull();
  expect(JSON.stringify(member)).not.toMatch(/organization-b|personal-other/);
  expect(member.template.content).toEqual(tools);
});

it("records each rule's and each choice's takeover in the audit log", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }, { scope: "personalOrganizations", mode: "required", takeOver: true }] });
  await fixture.asUser("owner");
  for (const takeOver of [false, true]) expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools", takeOver }] })).status).toBe(200);
  const audit = (action: string) => fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, action)).orderBy(schema.identityAudit.createdAt);
  expect(await audit("template.put")).toMatchObject([{ details: { rules: "2", ruleList: "organization:a:offered,personalOrganizations:required:takeOver" } }]);
  // Turning takeover on is told apart from saving the same choice again.
  expect((await audit("universe.templates.put")).map(row => (row.details as { templates: string }).templates)).toEqual(["tools", "tools:takeOver"]);
});

/// The entry at a path of a manifest, or null.
function subtreeOf(manifest: VfsManifest, path: string): TemplateManifestEntry | null {
  let entry: TemplateManifestEntry = { kind: "directory", entries: manifest.root.entries as Record<string, TemplateManifestEntry> };
  for (const segment of path.split("/")) {
    if (entry.kind !== "directory" || !Object.hasOwn(entry.entries, segment)) return null;
    entry = entry.entries[segment]!;
  }
  return entry;
}

/// The file at a path of a workspace's head in a universe, as text, or null.
function fileAt(universe: string, workspaceId: string, path: string): string | null {
  const runtimeUniverse = runtime.get(universe)!;
  const workspace = runtimeUniverse.workspaces.get(workspaceId);
  const entry = workspace ? subtreeOf(runtimeUniverse.snapshots.get(workspace.head)!, path) : null;
  if (!entry) return null;
  if (entry.kind !== "file") return "directory";
  const text = [...requests].reverse().flatMap(request => request.operation === "blobs/put" ? (request.params.blobs as Array<{ bytesBase64: string }>).map(blob => Buffer.from(blob.bytesBase64, "base64")) : [])
    .find(bytes => templateBlobRef(bytes) === entry.blob_ref);
  return text ? text.toString("utf8") : "unknown";
}

/// Someone writes a file into a workspace's head, as an agent or a person does.
function writeInto(universe: string, workspaceId: string, name: string) {
  const runtimeUniverse = runtime.get(universe)!;
  const workspace = runtimeUniverse.workspaces.get(workspaceId)!;
  const head = structuredClone(runtimeUniverse.snapshots.get(workspace.head)!);
  const bytes = new TextEncoder().encode("mine");
  (head.root.entries as Record<string, unknown>)[name] = { kind: "file", blob_ref: templateBlobRef(bytes), size_bytes: bytes.length, executable: false };
  head.totals = { files: head.totals.files + 1, bytes: head.totals.bytes + bytes.length };
  const ref = `edited-${workspace.revision}-${name}`;
  runtimeUniverse.snapshots.set(ref, head);
  workspace.head = ref; workspace.revision += 1;
}

type Report = { entries: Array<{ kind: string; resourceId: string; outcome: string; heldByTemplate?: string | null; message?: string }> };
const entriesOf = async (universe: string, template: string) => ((await link(universe, template))!.report as Report).entries;
const planOf = (plan: { changes: Array<{ handle: string; entries: unknown[]; dependents: unknown[] }> }, handle = "work") => plan.changes.find(change => change.handle === handle)!;

const skills = {
  workspaces: [{
    workspaceId: "skills", displayName: "Skills", contents: "managed",
    files: [
      { path: ".agents/skills/review", directory: [{ path: "SKILL.md", content: "Review carefully." }, { path: "run.sh", content: "#!/bin/sh\n", executable: true }] },
      { path: ".agents/prompts/style.md", content: "Write plainly." },
    ],
  }],
};
const notes = { workspaces: [{ workspaceId: "notes", displayName: "Notes", files: [{ path: "README.md", content: "Team notes." }] }] };

it("owns a managed workspace whole: creates it with its files, replaces a head that differs, and deletes it when dropped", async () => {
  await fixture.asUser("owner", true);
  const work = runtime.get(universes.work)!;
  await putTemplate("skills", { content: skills, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(work.workspaces.get("skills")).toMatchObject({ displayName: "Skills", revision: 1 });
  expect(fileAt(universes.work, "skills", ".agents/skills/review/SKILL.md")).toBe("Review carefully.");
  expect(subtreeOf(work.snapshots.get(work.workspaces.get("skills")!.head)!, ".agents/skills/review/run.sh")).toMatchObject({ executable: true });
  expect(await entriesOf("work", "skills")).toEqual([{ kind: "workspace", resourceId: "skills", outcome: "created" }]);
  expect(await owned("work")).toEqual(["workspace:skills:skills"]);
  expect((await json(await fixture.request("/universes/work/templates"))).resources).toContainEqual(expect.objectContaining({ kind: "workspace", resourceId: "skills", contents: "managed", owner: "template" }));

  // Applied again unchanged: nothing is written.
  requests = [];
  await fixture.request("/templates/skills/apply", "POST", {});
  await runTemplatePass(fixture.context);
  expect(writes("vfs/workspaces/update", universes.work)).toEqual([]);
  expect(await entriesOf("work", "skills")).toEqual([{ kind: "workspace", resourceId: "skills", outcome: "unchanged" }]);

  // Someone writes into it around the lock; the next apply puts the files back and reports it.
  writeInto(universes.work, "skills", "notes.md");
  await fixture.request("/templates/skills/apply", "POST", {});
  await runTemplatePass(fixture.context);
  expect(fileAt(universes.work, "skills", "notes.md")).toBeNull();
  expect(await entriesOf("work", "skills")).toEqual([{ kind: "workspace", resourceId: "skills", outcome: "updated", message: expect.stringContaining("changed outside the Platform") }]);

  // A changed template: the whole head is replaced in one move, files dropped from it included.
  const changed = { workspaces: [{ ...skills.workspaces[0]!, files: [{ path: ".agents/skills/review", directory: [{ path: "SKILL.md", content: "Review briefly." }] }] }] };
  expect(planOf(await json(await putTemplate("skills", { content: changed, dryRun: true }))).entries).toEqual([{ kind: "workspace", resourceId: "skills", action: "update" }]);
  await putTemplate("skills", { content: changed });
  requests = [];
  await runTemplatePass(fixture.context);
  expect(writes("vfs/workspaces/update", universes.work)).toHaveLength(1);
  expect(fileAt(universes.work, "skills", ".agents/skills/review/SKILL.md")).toBe("Review briefly.");
  expect(fileAt(universes.work, "skills", ".agents/skills/review/run.sh")).toBeNull();
  expect(fileAt(universes.work, "skills", ".agents/prompts/style.md")).toBeNull();

  // Another template declaring the same workspace collides.
  await putTemplate("more", { content: { workspaces: [{ workspaceId: "skills", files: [{ path: "extra.md", content: "x" }] }] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect((await link("work", "more"))!.status).toBe("incomplete");
  expect(await entriesOf("work", "more")).toEqual([{ kind: "workspace", resourceId: "skills", outcome: "skipped", heldByTemplate: "skills", message: "The template skills owns this id." }]);
  expect(fileAt(universes.work, "skills", "extra.md")).toBeNull();
  await putTemplate("more", { rules: [] });
  await runTemplatePass(fixture.context);

  // Dropped: the plan names the profiles that attach it, and the workspace is deleted.
  work.profiles.set("local", { profileId: "local", config: { features: { vfs: { workspaces: [{ workspaceId: "skills", access: "read", path: "/skills" }] } } }, revision: 1 });
  const dropped = planOf(await json(await putTemplate("skills", { content: { workspaces: [] }, dryRun: true })));
  expect(dropped.entries).toEqual([{ kind: "workspace", resourceId: "skills", action: "remove" }]);
  expect(dropped.dependents).toEqual([{ kind: "profile", resourceId: "local", dependsOn: { kind: "workspace", resourceId: "skills" } }]);
  await putTemplate("skills", { content: { workspaces: [] } });
  await runTemplatePass(fixture.context);
  expect(work.workspaces.has("skills")).toBe(false);
  expect(await entriesOf("work", "skills")).toEqual([{ kind: "workspace", resourceId: "skills", outcome: "removed" }]);
  expect(await owned("work")).toEqual([]);
});

it("creates an open workspace with its seed files, never touches its files, switches its contents and releases it", async () => {
  await fixture.asUser("owner", true);
  const work = runtime.get(universes.work)!;
  await putTemplate("notes", { content: notes, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(fileAt(universes.work, "notes", "README.md")).toBe("Team notes.");
  expect(await owned("work")).toEqual(["workspace:notes:notes"]);
  expect((await json(await fixture.request("/universes/work/templates"))).resources).toContainEqual(expect.objectContaining({ kind: "workspace", resourceId: "notes", contents: "open" }));

  // People write; changed seed files reach no installed universe, and a new name only renames it.
  writeInto(universes.work, "notes", "mine.md");
  const head = work.workspaces.get("notes")!.head;
  const reseeded = { workspaces: [{ ...notes.workspaces[0]!, displayName: "Team notes", files: [{ path: "OTHER.md", content: "Other." }] }] };
  expect(planOf(await json(await putTemplate("notes", { content: reseeded, dryRun: true }))).entries).toEqual([{ kind: "workspace", resourceId: "notes", action: "update" }]);
  await putTemplate("notes", { content: reseeded });
  await runTemplatePass(fixture.context);
  expect(work.workspaces.get("notes")).toMatchObject({ head, displayName: "Team notes" });
  expect(fileAt(universes.work, "notes", "OTHER.md")).toBeNull();
  await putTemplate("notes", { content: { workspaces: [{ ...reseeded.workspaces[0]!, contents: "open", files: [] }] } });
  requests = [];
  await runTemplatePass(fixture.context);
  expect(writes("vfs/workspaces/update", universes.work)).toEqual([]);
  expect(await entriesOf("work", "notes")).toEqual([{ kind: "workspace", resourceId: "notes", outcome: "unchanged" }]);

  // Open to managed replaces what was written into it, and the plan says so.
  const managed = { workspaces: [{ ...reseeded.workspaces[0]!, contents: "managed" }] };
  expect(planOf(await json(await putTemplate("notes", { content: managed, dryRun: true }))).entries).toEqual([
    { kind: "workspace", resourceId: "notes", action: "update", message: expect.stringContaining("replaced with the template's files") },
  ]);
  await putTemplate("notes", { content: managed });
  await runTemplatePass(fixture.context);
  expect(fileAt(universes.work, "notes", "mine.md")).toBeNull();
  expect(fileAt(universes.work, "notes", "README.md")).toBeNull();
  expect(fileAt(universes.work, "notes", "OTHER.md")).toBe("Other.");

  // Managed to open writes nothing and leaves its files.
  const before = work.workspaces.get("notes")!.head;
  requests = [];
  await putTemplate("notes", { content: reseeded });
  await runTemplatePass(fixture.context);
  expect(writes("vfs/workspaces/update", universes.work)).toEqual([]);
  expect(work.workspaces.get("notes")!.head).toBe(before);

  // Uninstalled: released, not deleted.
  writeInto(universes.work, "notes", "later.md");
  expect(planOf(await json(await putTemplate("notes", { rules: [], dryRun: true }))).entries).toEqual([{ kind: "workspace", resourceId: "notes", action: "release" }]);
  await putTemplate("notes", { rules: [] });
  await runTemplatePass(fixture.context);
  expect(await link("work", "notes")).toBeUndefined();
  expect(work.workspaces.has("notes")).toBe(true);
  expect(fileAt(universes.work, "notes", "later.md")).not.toBeNull();
  expect(await owned("work")).toEqual([]);
});

it("deletes a managed workspace when its template is uninstalled, and refuses a profile that attaches one with edit", async () => {
  await fixture.asUser("owner", true);
  const work = runtime.get(universes.work)!;
  const attach = (access: "read" | "edit") => ({ profileId: "reviewer", config: { features: { vfs: { workspaces: [{ workspaceId: "skills", access, path: "/skills" }] } } } });
  // The template's own profile is refused when the template is stored.
  const refused = await putTemplate("skills", { content: { ...skills, profiles: [attach("edit")] }, rules: [required("a")] });
  expect(refused.status).toBe(400);
  expect(JSON.stringify(await json(refused))).toContain("attaches the managed workspace skills with edit; managed workspaces are read-only");
  await putTemplate("skills", { content: { ...skills, profiles: [attach("read")] }, rules: [required("a")] });
  // Another template's profile fails at its apply.
  await putTemplate("agents", { content: { profiles: [{ ...attach("edit"), profileId: "editor" }] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(work.profiles.has("reviewer")).toBe(true);
  expect(work.profiles.has("editor")).toBe(false);
  expect((await link("work", "agents"))!.status).toBe("incomplete");
  expect(await entriesOf("work", "agents")).toEqual([{ kind: "profile", resourceId: "editor", outcome: "failed", message: "The profile attaches the managed workspace skills with edit; managed workspaces are read-only." }]);
  expect(await owned("work")).toEqual(["profile:reviewer:skills", "workspace:skills:skills"]);

  await putTemplate("agents", { rules: [] });
  expect(planOf(await json(await putTemplate("skills", { rules: [], dryRun: true }))).entries).toEqual([
    { kind: "profile", resourceId: "reviewer", action: "remove" }, { kind: "workspace", resourceId: "skills", action: "remove" },
  ]);
  await putTemplate("skills", { rules: [] });
  await runTemplatePass(fixture.context);
  expect(work.workspaces.has("skills")).toBe(false);
  expect(work.profiles.size).toBe(0);
});

it("copies workspaces as a starter: creates missing ones with their files, leaves existing ones alone, and owns nothing", async () => {
  await fixture.asUser("owner", true);
  const mine = runtime.get(universes.mine)!;
  mine.workspaces.set("notes", { revision: 3, head: "empty", displayName: "Mine" });
  const content = { workspaces: [...skills.workspaces, ...notes.workspaces] };
  const planned = await json(await putTemplate("kit", { content, rules: [{ scope: "personalOrganizations", mode: "required", starter: true }], dryRun: true }));
  expect(planOf(planned, "mine").entries).toEqual([{ kind: "workspace", resourceId: "skills", action: "create" }, { kind: "workspace", resourceId: "notes", action: "present" }]);
  await putTemplate("kit", { content, rules: [{ scope: "personalOrganizations", mode: "required", starter: true }] });
  await runTemplatePass(fixture.context);
  expect((await link("mine", "kit"))!.status).toBe("copied");
  expect(outcomes((await link("mine", "kit"))!.report)).toEqual({ "workspace:skills": "created", "workspace:notes": "present" });
  expect(fileAt(universes.mine, "skills", ".agents/prompts/style.md")).toBe("Write plainly.");
  expect(mine.workspaces.get("notes")).toEqual({ revision: 3, head: "empty", displayName: "Mine" });
  expect(await owned("mine")).toEqual([]);
});

it("copies a starter template once: free ids are created, taken ones left alone, nothing is owned, and later versions do not arrive", async () => {
  const mine = runtime.get(universes.mine)!;
  mine.profiles.set("analyst", { profileId: "analyst", instructions: { type: "text", text: "My own." }, revision: 3 });
  await fixture.asUser("owner", true);
  expect((await putTemplate("tools", { content: tools, rules: [{ scope: "personalOrganizations", mode: "required", starter: true, takeOver: true }] })).status).toBe(400);
  const planned = await json(await putTemplate("tools", { content: tools, rules: [{ scope: "personalOrganizations", mode: "required", starter: true }], dryRun: true }));
  expect(planned.changes).toMatchObject([{ handle: "mine", link: "copied" }]);
  expect(planned.changes[0].entries.map((entry: { resourceId: string; action: string }) => `${entry.resourceId}:${entry.action}`)).toEqual(["tracker-token:create", "agentRun:create", "warehouse:create", "docs:create", "analyst:present"]);
  await putTemplate("tools", { content: tools, rules: [{ scope: "personalOrganizations", mode: "required", starter: true }] });
  await runTemplatePass(fixture.context);
  const copied = (await link("mine"))!;
  expect(copied).toMatchObject({ status: "copied", appliedHash: contentHash(tools) });
  expect(outcomes(copied.report)).toEqual({ "credential:tracker-token": "created", "modelDefault:agentRun": "created", "mcpServer:warehouse": "created", "mcpServer:docs": "created", "profile:analyst": "present" });
  expect(await owned("mine")).toEqual([]);
  expect(mine.profiles.get("analyst")!.instructions).toEqual({ type: "text", text: "My own." });
  expect((await json(await fixture.request("/templates/tools"))).links).toMatchObject([{ universeHandle: "mine", status: "copied", starter: true }]);

  // A new version reaches nobody, and the loop never picks a copy.
  await putTemplate("tools", { content: { ...tools, profiles: [] } });
  requests = [];
  expect(await runTemplatePass(fixture.context)).toBe(0);
  expect((await link("mine"))!.status).toBe("copied");

});

it("lets an Owner add an offered starter template, and add it again, which creates only what is missing", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("kit", { content: { mcpServers: tools.mcpServers }, rules: [{ scope: "organization", organization: "a", mode: "offered", starter: true }] });
  await fixture.asUser("owner");
  expect((await json(await fixture.request("/universes/work/templates"))).templates).toMatchObject([{ handle: "kit", mode: "offered", linked: false, starter: true, link: null }]);
  const added = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "kit" }] }));
  expect(added.changes).toMatchObject([{ templateHandle: "kit", link: "copied" }]);
  await runTemplatePass(fixture.context);
  expect(await link("work", "kit")).toMatchObject({ status: "copied" });
  expect(await owned("work")).toEqual([]);

  const work = runtime.get(universes.work)!;
  work.servers.delete("docs");
  requests = [];
  const again = await json(await fixture.request("/universes/work/templates/apply", "POST", { template: "kit" }));
  expect(again.templates.find((entry: { handle: string }) => entry.handle === "kit")).toMatchObject({ starter: true, link: { status: "copied" } });
  expect(outcomes((await link("work", "kit"))!.report)).toEqual({ "mcpServer:warehouse": "present", "mcpServer:docs": "created" });
  expect(writes("mcp/servers/put", universes.work).map(request => request.params.server.serverId)).toEqual(["docs"]);

  // Leaving it out ends the link; the copies stay.
  const left = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [] }));
  expect(left.changes).toMatchObject([{ templateHandle: "kit", link: "unlinked" }]);
  expect(await link("work", "kit")).toBeUndefined();
  expect(work.servers.size).toBe(2);
});

it("switches a rule between managed and starter: an install becomes a copy that keeps its resources, a copy becomes an install that meets them", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  const toStarter = await json(await putTemplate("tools", { rules: [{ ...required("a"), starter: true }] }));
  expect(toStarter.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["lab:unlinked", "work:unlinked"]);
  expect(await link("work")).toMatchObject({ status: "copied", appliedHash: contentHash(tools) });
  expect(await owned("work")).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(2);
  expect(await runTemplatePass(fixture.context)).toBe(0);

  const toManaged = await json(await putTemplate("tools", { rules: [required("a")] }));
  expect(toManaged.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toEqual(["lab:added", "work:added"]);
  expect((await link("work"))!.status).toBe("pending");
  await runTemplatePass(fixture.context);
  expect((await link("work"))!.status).toBe("incomplete");
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "mcpServer:warehouse": "skipped", "profile:analyst": "skipped" });
});

it("attaches the shared vaults a template lists where the vault's rules allow, and detaches them when it is uninstalled", async () => {
  runtime.get(universes.work)!.vaults = [];
  await fixture.db.insert(schema.vaultRules).values({ vaultId: analystKeys, scope: "organization", organizationId: "organization-a", mode: "offered" });
  await fixture.asUser("owner", true);
  const listed = { ...tools, vaults: ["analyst-keys"] };
  const plan = await json(await putTemplate("tools", { content: listed, rules: [required("a"), required()], dryRun: true }));
  const byHandle = Object.fromEntries(plan.changes.map((change: { handle: string }) => [change.handle, change]));
  expect(byHandle.work.entries[0]).toEqual({ kind: "vault", resourceId: "analyst-keys", action: "attach" });
  expect(byHandle.work.missingVaults).toEqual([]);
  expect(byHandle.mine.entries[0]).toEqual({ kind: "vault", resourceId: "analyst-keys", action: "skip", message: "Not offered to this universe by the vault's rules." });
  expect(byHandle.mine.missingVaults).toEqual(["analyst-keys"]);

  await putTemplate("tools", { content: listed, rules: [required("a"), required()] });
  await runTemplatePass(fixture.context);
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);
  // Attached before the servers that name it were written.
  const attach = requests.findIndex(request => request.operation === "deployment/universes/vaults/put" && request.universe === universes.work);
  expect(attach).toBeGreaterThanOrEqual(0);
  expect(attach).toBeLessThan(requests.findIndex(request => request.operation === "mcp/servers/put" && request.universe === universes.work));
  expect(await link("work")).toMatchObject({ status: "applied" });
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "vault:analyst-keys": "created" });
  // Not offered to a personal organization: reported, and the install is incomplete.
  expect(outcomes((await link("mine"))!.report)).toMatchObject({ "vault:analyst-keys": "skipped" });
  expect((await link("mine"))!.status).toBe("incomplete");
  const vaults = await json(await fixture.request("/universes/work/vaults"));
  expect(vaults.vaults).toMatchObject([{ vaultId: analystKeys, chosen: false, attached: true, templates: [{ handle: "tools" }] }]);

  // Uninstalled: the servers go first, then the vault.
  await putTemplate("tools", { rules: [required()] });
  await runTemplatePass(fixture.context);
  expect(await link("work")).toBeUndefined();
  expect(runtime.get(universes.work)!.vaults).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(0);
});

it("makes a starter copy again after a repair or an Add again, even when the links are synced before the copy runs", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("kit", { content: { mcpServers: tools.mcpServers }, rules: [{ ...required("a"), starter: true }] });
  await runTemplatePass(fixture.context);
  expect(await link("lab", "kit")).toMatchObject({ status: "copied" });

  // The runtime lost Lab; the repair asks for the copy again, and the next pass syncs the links first.
  runtime.delete(universes.lab);
  const [lab] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.handle, "lab"));
  expect((await fixture.request(`/api/ui/universes/${lab!.id}/engine`, "POST")).status).toBe(200);
  expect((await link("lab", "kit"))!.status).toBe("pending");
  await runTemplatePass(fixture.context, { sync: true });
  expect(await link("lab", "kit")).toMatchObject({ status: "copied" });
  expect([...runtime.get(universes.lab)!.servers.keys()]).toEqual(["warehouse", "docs"]);

  // An Add again that the runtime cannot finish stays pending through a sync, and copies once it answers.
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  const work = runtime.get(universes.work)!;
  work.servers.delete("docs");
  unreachable.add("mcp/servers/put");
  await fixture.asUser("owner");
  expect((await fixture.request("/universes/work/templates/apply", "POST", { template: "kit" })).status).toBe(200);
  expect((await link("work", "kit"))!.status).toBe("pending");
  await runTemplatePass(fixture.context, { sync: true });
  expect((await link("work", "kit"))!.status).toBe("pending");
  unreachable.clear();
  await fixture.db.update(schema.universeTemplates).set({ nextAttemptAt: new Date(Date.now() - 1000) });
  await runTemplatePass(fixture.context);
  expect(await link("work", "kit")).toMatchObject({ status: "copied" });
  expect(work.servers.has("docs")).toBe(true);
  error.mockRestore();
});

it("lets a link being removed that is chosen again as a starter copy go of what it owned, and a copy never keeps ownership rows", async () => {
  const offered = { scope: "organization", organization: "a", mode: "offered" };
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [offered] });
  await fixture.asUser("owner");
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(200);
  await runTemplatePass(fixture.context);
  expect(await owned("work")).toHaveLength(5);
  // Left out, then handed out as a copy and chosen again before the removal ran.
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [] })).status).toBe(200);
  expect(await link("work")).toMatchObject({ status: "removing" });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { rules: [{ ...offered, starter: true }] });
  await fixture.asUser("owner");
  const chosen = await json(await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] }));
  expect(chosen.changes).toMatchObject([{ templateHandle: "tools", link: "copied" }]);
  expect(await link("work")).toMatchObject({ status: "pending" });
  expect(await owned("work")).toEqual([]);
  await runTemplatePass(fixture.context);
  expect(await link("work")).toMatchObject({ status: "copied" });
  expect(await owned("work")).toEqual([]);
  expect(runtime.get(universes.work)!.servers.size).toBe(2);

  // A copy made again lets go of any row its link still holds.
  const [template] = await fixture.db.select().from(schema.templates).where(eq(schema.templates.handle, "tools"));
  const [work] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.handle, "work"));
  await fixture.db.insert(schema.universeTemplateResources).values({ universeId: work!.id, templateId: template!.id, kind: "mcpServer", resourceId: "docs", path: "" });
  expect((await fixture.request("/universes/work/templates/apply", "POST", { template: "tools" })).status).toBe(200);
  expect(await link("work")).toMatchObject({ status: "copied" });
  expect(await owned("work")).toEqual([]);
});

it("applies an install again once a removal frees an id it skipped because the removed template held it", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("first", { content: { profiles: [{ profileId: "analyst", displayName: "First" }] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  await putTemplate("second", { content: { profiles: [{ profileId: "analyst", displayName: "Second" }] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(await link("work", "second")).toMatchObject({ status: "incomplete" });

  await putTemplate("first", { rules: [] });
  expect(await runTemplatePass(fixture.context)).toBe(2);
  expect(await link("work", "first")).toBeUndefined();
  expect((await link("work", "second"))!.status).toBe("pending");
  await runTemplatePass(fixture.context);
  expect(await link("work", "second")).toMatchObject({ status: "applied" });
  expect(runtime.get(universes.work)!.profiles.get("analyst")).toMatchObject({ displayName: "Second" });
  expect(await owned("work")).toEqual(["profile:analyst:second"]);
});

it("does not remove what a template dropped when the install is unlinked while its apply is under way", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  await fixture.asUser("owner");
  expect((await fixture.request("/universes/work/templates", "PUT", { templates: [{ template: "tools" }] })).status).toBe(200);
  await runTemplatePass(fixture.context);
  // The template drops the docs server; while its apply writes, the Owner unlinks it to keep the server.
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: { ...tools, mcpServers: [tools.mcpServers[0]!] } });
  duringWrite("credentials/put", universes.work, async () => {
    await fixture.asUser("owner");
    expect((await fixture.request("/universes/work/templates", "PUT", { templates: [], unlink: ["tools"] })).status).toBe(200);
  });
  requests = [];
  await runTemplatePass(fixture.context);
  expect(await link("work")).toBeUndefined();
  expect(await owned("work")).toEqual([]);
  expect(runtime.get(universes.work)!.servers.has("docs")).toBe(true);
  expect(writes("mcp/servers/delete")).toEqual([]);
});

it("deletes a template deleted with removal once its links are gone, even when a deleted universe took them", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required()] });
  await runTemplatePass(fixture.context);
  expect((await fixture.request("/templates/tools", "DELETE")).status).toBe(200);
  expect(await link("mine")).toMatchObject({ status: "removing" });
  // Mine is deleted before the removal runs: its links go with it.
  await fixture.db.delete(schema.universes).where(eq(schema.universes.handle, "mine"));
  expect(await fixture.db.select().from(schema.templates)).toHaveLength(1);
  await runTemplatePass(fixture.context, { sync: true });
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
});

it("deletes a template deleted with removal as soon as deleting a universe takes its last link", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect((await fixture.request("/templates/tools", "DELETE")).status).toBe(200);
  expect((await fixture.request("/api/ui/universes/work", "DELETE")).status).toBe(200);
  expect(await fixture.db.select().from(schema.templates)).toHaveLength(1);
  expect((await fixture.request("/api/ui/universes/lab", "DELETE")).status).toBe(200);
  // No sync pass ran: the deletion itself took the template.
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
});

it("keeps a link being removed while the runtime refuses to detach its vaults, and ends it once the detach goes through", async () => {
  runtime.get(universes.work)!.vaults = [];
  await fixture.db.insert(schema.vaultRules).values({ vaultId: analystKeys, scope: "organization", organizationId: "organization-a", mode: "offered" });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: { ...tools, vaults: ["analyst-keys"] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);

  refusals.set(`deployment/universes/vaults/put:${universes.work}`, "conflict");
  await putTemplate("tools", { rules: [required()] });
  await runTemplatePass(fixture.context);
  // What it managed is removed; the link stays, with the refusal reported and a retry due later.
  expect(runtime.get(universes.work)!.servers.size).toBe(0);
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);
  const kept = (await link("work"))!;
  expect(kept).toMatchObject({ status: "removing", attempts: 1 });
  expect(kept.nextAttemptAt).not.toBeNull();
  expect(outcomes(kept.report)).toMatchObject({ "vault:analyst-keys": "failed" });

  refusals.clear();
  await fixture.db.update(schema.universeTemplates).set({ nextAttemptAt: null }).where(eq(schema.universeTemplates.universeId, kept.universeId));
  await runTemplatePass(fixture.context);
  expect(await link("work")).toBeUndefined();
  expect(runtime.get(universes.work)!.vaults).toEqual([]);
});

it("does not settle an install as applied while the runtime refuses to detach a vault its template dropped", async () => {
  runtime.get(universes.work)!.vaults = [];
  await fixture.db.insert(schema.vaultRules).values({ vaultId: analystKeys, scope: "organization", organizationId: "organization-a", mode: "offered" });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: { ...tools, vaults: ["analyst-keys"] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect((await link("work"))!.status).toBe("applied");

  refusals.set(`deployment/universes/vaults/put:${universes.work}`, "conflict");
  await putTemplate("tools", { content: tools });
  await runTemplatePass(fixture.context);
  const settled = (await link("work"))!;
  expect(settled.status).toBe("incomplete");
  expect(outcomes(settled.report)).toMatchObject({ "vault:analyst-keys": "failed" });
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);
});

it("keeps the expiry a member set on a managed credential when the template is applied again", async () => {
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  const credential = runtime.get(universes.work)!.credentials.get("tracker-token") as Record<string, unknown>;
  credential.expiresAtMs = 1_900_000_000_000;
  requests = [];
  await putTemplate("tools", { content: { ...tools, credentials: [{ ...tools.credentials[0]!, displayName: "Tracker token" }] } });
  await runTemplatePass(fixture.context);
  const write = requests.find(request => request.operation === "credentials/put" && request.params.vault === universes.work)!;
  expect(write.params).toMatchObject({ displayName: "Tracker token", expiresAtMs: 1_900_000_000_000 });
  expect(runtime.get(universes.work)!.credentials.get("tracker-token")).toMatchObject({ displayName: "Tracker token", expiresAtMs: 1_900_000_000_000 });
  expect(outcomes((await link("work"))!.report)).toMatchObject({ "credential:tracker-token": "updated" });
});

it("plans a vault the universe's limit leaves out as skipped, with the limit as the reason", async () => {
  const chosen = Array.from({ length: 7 }, (_, index) => ({ vaultId: `bbbbbbbb-0000-4000-8000-00000000000${index}`, handle: `chosen-${index}` }));
  sharedVaults.push(...chosen);
  try {
    runtime.get(universes.work)!.vaults = [...chosen];
    await fixture.db.insert(schema.vaultRules).values([analystKeys, ...chosen.map(vault => vault.vaultId)].map(vaultId => ({ vaultId, scope: "organization" as const, organizationId: "organization-a", mode: "offered" as const })));
    const work = (await fixture.db.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.handle, "work")))[0]!;
    await fixture.db.insert(schema.universeVaultChoices).values(chosen.map((vault, position) => ({ universeId: work.id, vaultId: vault.vaultId, position })));
    await fixture.asUser("owner", true);
    const plan = await json(await putTemplate("tools", { content: { ...tools, vaults: ["analyst-keys"] }, rules: [required("a")], dryRun: true }));
    const byHandle = Object.fromEntries(plan.changes.map((change: { handle: string }) => [change.handle, change]));
    expect(byHandle.work.entries[0]).toEqual({ kind: "vault", resourceId: "analyst-keys", action: "skip", message: "The universe already uses the most shared vaults it can (7)." });
    expect(byHandle.work.missingVaults).toEqual(["analyst-keys"]);
    expect(byHandle.lab.entries[0]).toEqual({ kind: "vault", resourceId: "analyst-keys", action: "attach" });
  } finally {
    sharedVaults.splice(1);
  }
});

it("keeps the vaults an install held as the universe's own choices when a change drops them from the template and unlinks it", async () => {
  runtime.get(universes.work)!.vaults = [];
  await fixture.db.insert(schema.vaultRules).values({ vaultId: analystKeys, scope: "organization", organizationId: "organization-a", mode: "offered" });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: { ...tools, vaults: ["analyst-keys"] }, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);

  const changed = await json(await putTemplate("tools", { content: tools, rules: [required()], unlink: true }));
  expect(changed.changes.map((change: { handle: string; link: string }) => `${change.handle}:${change.link}`)).toContain("work:unlinked");
  expect(await link("work")).toBeUndefined();
  const work = (await fixture.db.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.handle, "work")))[0]!;
  expect((await fixture.db.select().from(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, work.id))).map(choice => choice.vaultId)).toEqual([analystKeys]);
  expect(runtime.get(universes.work)!.vaults.map(vault => vault.handle)).toEqual(["analyst-keys"]);
});

// --- universe documents --------------------------------------------------------

const documentContent = {
  credentials: [{ credentialId: "tracker-token", displayName: "Tracker", audience: "https://tracker.example.com" }],
  modelDefaults: { agentRun: tools.modelDefaults.agentRun },
  mcpServers: [
    { serverId: "tracker", serverUrl: "https://tracker.example.com/mcp", defaultServerLabel: "tracker", headers: { "x-api-key": { type: "credential", credentialId: "tracker-token" } } },
    { serverId: "local", serverUrl: "https://local.example.com/mcp", defaultServerLabel: "local" },
  ],
  profiles: [{ profileId: "analyst", displayName: "Analyst", instructions: { type: "text", text: "Help analysts." } }],
  workspaces: [{ workspaceId: "notes", displayName: "Notes", files: [{ path: "README.md", content: "Team notes." }] }],
};
const putDocument = (body: Record<string, unknown>, universe = "work") => fixture.request(`/universes/${universe}/document`, "PUT", body);
async function documentRows() {
  const rows = await fixture.db.select({ row: schema.universeTemplateResources }).from(schema.universeTemplateResources)
    .innerJoin(schema.templates, eq(schema.templates.id, schema.universeTemplateResources.templateId))
    .where(eq(schema.templates.universeId, fixture.universe.id));
  return rows.map(({ row }) => `${row.kind}:${row.resourceId}${row.path ? `:${row.path}` : ""}`).sort();
}

it("applies a universe document in two steps as an install that takes over what it names, and keeps it out of every template list", async () => {
  await fixture.asUser("owner");
  const work = runtime.get(universes.work)!;
  // A server the universe already has, which no template owns: the document takes it over.
  work.servers.set("local", { serverId: "local", serverUrl: "https://old.example.com/mcp", defaultServerLabel: "local", status: "active", revision: 4 });

  const first = await putDocument({ content: documentContent, stage: "credentials" });
  expect(first.status).toBe(200);
  const credentials = await json(first);
  expect(credentials.plan).toMatchObject({ handle: "work", templateHandle: "the universe document", link: "added", entries: [] });
  expect(credentials.link).toMatchObject({ templateHandle: "the universe document", status: "pending", mode: "required", takeOver: true, starter: false });
  expect(outcomes(credentials.link.report)).toEqual({ "credential:tracker-token": "created" });
  expect([...work.credentials.keys()]).toEqual(["tracker-token"]);
  expect(work.servers.get("local")!.serverUrl).toBe("https://old.example.com/mcp");
  expect(await documentRows()).toEqual(["credential:tracker-token"]);
  // The background loop leaves a step's link to the next step.
  expect(await runTemplatePass(fixture.context)).toBe(0);

  const rest = await json(await putDocument({ content: documentContent, stage: "rest" }));
  expect(rest.link).toMatchObject({ status: "applied", upToDate: true });
  expect(outcomes(rest.link.report)).toEqual({
    "credential:tracker-token": "created", "modelDefault:agentRun": "created", "mcpServer:tracker": "created", "mcpServer:local": "takenOver",
    "workspace:notes": "created", "profile:analyst": "created",
  });
  expect(work.servers.get("local")!.serverUrl).toBe("https://local.example.com/mcp");
  expect(fileAt(universes.work, "notes", "README.md")).toBe("Team notes.");
  expect(await documentRows()).toEqual(["credential:tracker-token", "mcpServer:local", "mcpServer:tracker", "modelDefault:agentRun", "profile:analyst", "workspace:notes"]);

  // Read back, and shown as the document's in the universe's resources, but never as a template.
  const read = await json(await fixture.request("/universes/work/document"));
  expect(read.document).toMatchObject({ content: documentContent, starter: false });
  expect(read.link).toMatchObject({ status: "applied" });
  const templates = await json(await fixture.request("/universes/work/templates"));
  expect(templates.templates).toEqual([]);
  expect(templates.resources).toContainEqual({ kind: "profile", resourceId: "analyst", owner: "document", templateId: read.link.templateId, templateHandle: "the universe document", templateDisplayName: null });
  expect(templates.resources).toContainEqual({ kind: "workspace", resourceId: "notes", contents: "open", owner: "document", templateId: read.link.templateId, templateHandle: "the universe document", templateDisplayName: null });
  await fixture.asUser("owner", true);
  expect((await json(await fixture.request("/templates"))).templates).toEqual([]);
  expect((await fixture.request(`/templates/${read.link.templateId}`)).status).toBe(404);
  expect((await fixture.request(`/templates/universe-document:${fixture.universe.id}`)).status).toBe(404);
  expect((await fixture.request(`/templates/${read.link.templateId}/apply`, "POST", {})).status).toBe(404);

  const audit = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "universe.document.put"));
  expect(audit.map(event => event.details)).toMatchObject([
    { credentials: "1", modelDefaults: "1", mcpServers: "2", profiles: "1", workspaces: "1", created: true, stage: "credentials" },
    { created: false, stage: "rest" },
  ]);
});

it("removes what a document drops, releases the sections it leaves out, and plans both without writing", async () => {
  await fixture.asUser("owner");
  const work = runtime.get(universes.work)!;
  await putDocument({ content: documentContent });
  expect((await link("work", `universe-document:${fixture.universe.id}`))!.status).toBe("applied");

  // Credentials, profiles and workspaces are left out; one server is dropped; the model default slots are emptied.
  const next = { mcpServers: [documentContent.mcpServers[1]!], modelDefaults: {} };
  requests = [];
  const plan = await json(await putDocument({ content: next, dryRun: true }));
  expect(plan.plan.link).toBe("kept");
  expect(plan.plan.entries).toEqual([
    { kind: "mcpServer", resourceId: "local", action: "unchanged" },
    { kind: "mcpServer", resourceId: "tracker", action: "remove" },
    { kind: "modelDefault", resourceId: "agentRun", action: "remove" },
  ]);
  expect(requests.filter(request => !["initialize", "credentials/list", "models/defaults/read", "mcp/servers/list", "profiles/list", "vaults/list", "vfs/workspaces/list", "profiles/read"].includes(request.operation))).toEqual([]);
  expect(await documentRows()).toHaveLength(6);

  const applied = await json(await putDocument({ content: next }));
  expect(applied.link.status).toBe("applied");
  expect(outcomes(applied.link.report)).toEqual({ "mcpServer:local": "unchanged", "mcpServer:tracker": "removed", "modelDefault:agentRun": "removed" });
  expect([...work.servers.keys()]).toEqual(["local"]);
  expect(work.defaults.agentRun).toBeNull();
  // Released, not removed: the resources stay, and nothing manages them.
  expect([...work.credentials.keys()]).toEqual(["tracker-token"]);
  expect(work.credentials.get("tracker-token")!.status).toBe("active");
  expect([...work.profiles.keys()]).toEqual(["analyst"]);
  expect(fileAt(universes.work, "notes", "README.md")).not.toBeNull();
  expect(await documentRows()).toEqual(["mcpServer:local"]);
});

it("copies a starter document once, creates only what is missing when applied again, and switches between starter and managed", async () => {
  await fixture.asUser("owner");
  const work = runtime.get(universes.work)!;
  const starter = await json(await putDocument({ content: documentContent, starter: true }));
  expect(starter.plan.link).toBe("copied");
  expect(starter.link).toMatchObject({ status: "copied", starter: true, takeOver: false });
  expect([...work.servers.keys()].sort()).toEqual(["local", "tracker"]);
  expect(await documentRows()).toEqual([]);
  expect((await json(await fixture.request("/universes/work/document"))).document.starter).toBe(true);

  // An edit stays; a deleted server comes back.
  work.servers.get("local")!.serverUrl = "https://edited.example.com/mcp";
  work.servers.delete("tracker");
  const again = await json(await putDocument({ content: documentContent, starter: true }));
  expect(again.link.status).toBe("copied");
  expect(outcomes(again.link.report)).toMatchObject({ "mcpServer:tracker": "created", "mcpServer:local": "present", "profile:analyst": "present" });
  expect(work.servers.get("local")!.serverUrl).toBe("https://edited.example.com/mcp");

  // Managed from now on: it takes over what it names.
  const managed = await json(await putDocument({ content: documentContent }));
  expect(managed.plan.link).toBe("added");
  expect(managed.link).toMatchObject({ status: "applied", starter: false });
  expect(work.servers.get("local")!.serverUrl).toBe("https://local.example.com/mcp");
  expect(await documentRows()).toHaveLength(6);

  // A starter again: unlinked, everything stays and nothing is managed.
  const unlinked = await json(await putDocument({ content: documentContent, starter: true }));
  expect(unlinked.link.status).toBe("copied");
  expect(await documentRows()).toEqual([]);
  expect([...work.servers.keys()].sort()).toEqual(["local", "tracker"]);
});

it("ends a document's install by uninstalling it, or by unlinking it, which keeps its resources", async () => {
  await fixture.asUser("owner");
  const work = runtime.get(universes.work)!;
  const document = () => fixture.db.select().from(schema.templates).where(eq(schema.templates.universeId, fixture.universe.id));
  await putDocument({ content: documentContent });

  const planned = await json(await fixture.request("/universes/work/document", "DELETE", { dryRun: true }));
  expect(planned.plan).toMatchObject({ link: "removed", templateHandle: "the universe document" });
  expect(planned.plan.entries.map((entry: { kind: string; resourceId: string; action: string }) => `${entry.kind}:${entry.resourceId}:${entry.action}`)).toEqual([
    "profile:analyst:remove", "workspace:notes:release", "mcpServer:local:remove", "mcpServer:tracker:remove", "modelDefault:agentRun:remove", "credential:tracker-token:remove",
  ]);
  expect(planned.plan.dependents).toEqual([]);
  expect(await document()).toHaveLength(1);

  // Unlinked: the install goes at once, the resources stay and nothing locks them.
  expect((await json(await fixture.request("/universes/work/document", "DELETE", { unlink: true }))).plan.link).toBe("unlinked");
  expect(await document()).toEqual([]);
  expect(await documentRows()).toEqual([]);
  expect([...work.servers.keys()].sort()).toEqual(["local", "tracker"]);
  expect(await json(await fixture.request("/universes/work/document"))).toEqual({ document: null, link: null });
  expect((await fixture.request("/universes/work/document", "DELETE", {})).status).toBe(404);

  // Uninstalled: the background loop removes what it manages, then the install.
  await putDocument({ content: documentContent });
  expect((await json(await fixture.request("/universes/work/document", "DELETE", {}))).plan.link).toBe("removed");
  expect(await json(await fixture.request("/universes/work/document"))).toMatchObject({ document: null, link: { status: "removing" } });
  await runTemplatePass(fixture.context);
  expect(work.servers.size).toBe(0);
  expect(work.profiles.size).toBe(0);
  expect(work.credentials.get("tracker-token")!.status).toBe("revoked");
  // An open workspace is released, not deleted.
  expect(fileAt(universes.work, "notes", "README.md")).toBe("Team notes.");
  expect(await document()).toEqual([]);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "universe.document.delete"))).toHaveLength(2);
});

it("asks for each section's universe actions, not template management", async () => {
  await fixture.db.insert(schema.universeGrants).values({ universeId: fixture.universe.id, userId: "creator", role: "contributor" });
  await fixture.asUser("viewer");
  expect(await json(await fixture.request("/universes/work/document"))).toEqual({ document: null, link: null });
  expect((await putDocument({ content: { profiles: [] } })).status).toBe(403);
  await fixture.asUser("creator");
  const refused = await putDocument({ content: { credentials: [] } });
  expect(refused.status).toBe(403);
  expect((await json(refused)).detail).toBe("universe permission required: configureResource");
  // An Operator holds every section's actions.
  await fixture.db.update(schema.universeGrants).set({ role: "operator" }).where(eq(schema.universeGrants.userId, "creator"));
  expect((await putDocument({ content: { profiles: [], workspaces: [] } })).status).toBe(200);
  // A read-only credential writes nothing.
  fixture.setSubject({ ...userSubject("owner"), credential: { kind: "personalKey", id: "key", restrictions: { readOnly: true } } });
  expect((await putDocument({ content: {} })).status).toBe(403);
  expect((await fixture.request("/universes/work/document", "DELETE", {})).status).toBe(403);
  // A secret is never stored.
  await fixture.asUser("owner");
  expect((await putDocument({ content: { credentials: [{ credentialId: "token", secret: "s" }] } })).status).toBe(400);
});

it("names the universe document as the holder of an id a template also declares", async () => {
  await fixture.asUser("owner");
  await putDocument({ content: { profiles: documentContent.profiles } });
  await fixture.asUser("owner", true);
  await putTemplate("tools", { content: tools, rules: [required("a")] });
  await runTemplatePass(fixture.context);
  const report = (await link("work"))!.report as { entries: Array<{ kind: string; resourceId: string; outcome: string; heldByTemplate?: string | null; message?: string }> };
  expect(report.entries.find(entry => entry.kind === "profile")).toEqual({
    kind: "profile", resourceId: "analyst", outcome: "skipped", heldByTemplate: "the universe document", message: "The universe document owns this id.",
  });
});

it("installs a template's files from the template store, copying into each universe only the blobs it lacks", async () => {
  await fixture.asUser("owner", true);
  const storeId = await templateStoreUniverseId(fixture.context);
  expect(storeId).toBe(TEMPLATE_STORE_UNIVERSE_ID);
  const store = runtime.get(storeId)!;
  // The store is created once, protected, and is no universe of the Platform's.
  expect(await templateStoreUniverseId(fixture.context)).toBe(storeId);
  expect(writes("deployment/universes/create").map(request => request.params)).toEqual([expect.objectContaining({ universeId: storeId, protected: true })]);
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, storeId))).toEqual([]);

  // What the CLI uploads: the blobs and one committed snapshot, in the store.
  const files = [
    { path: "SKILL.md", content: "Review carefully." },
    { path: "assets/data.bin", contentBase64: Buffer.from(new Uint8Array(300_000).fill(3)).toString("base64") },
  ];
  const manifest = workspaceManifest(files);
  for (const leaf of workspaceLeaves(files)) { store.blobs.add(leaf.blobRef); store.bytes.set(leaf.blobRef, leaf.bytes); }
  const snapshotRef = templateBlobRef(new TextEncoder().encode(JSON.stringify(manifest)));
  store.snapshots.set(snapshotRef, manifest);
  const kit = { workspaces: [{ workspaceId: "kit", displayName: "Kit", contents: "managed", snapshotRef }] };

  // A snapshot the store lacks is refused; a dry run, before the upload, goes through.
  const missing = { workspaces: [{ workspaceId: "kit", contents: "managed", snapshotRef: `sha256:${"0".repeat(64)}` }] };
  const refused = await putTemplate("kit", { content: missing, rules: [required("a")] });
  expect(refused.status).toBe(400);
  expect((await json(refused)).detail).toContain("not in the template store");
  const planned = await putTemplate("kit", { content: missing, rules: [required("a")], dryRun: true });
  expect(planned.status).toBe(200);
  expect(planOf(await json(planned)).entries).toEqual([{ kind: "workspace", resourceId: "kit", action: "create" }]);

  expect((await putTemplate("kit", { content: kit, rules: [required("a")] })).status).toBe(200);
  // The template's own store workspace shows its files, a folder per declared workspace.
  const [{ id: templateId }] = await fixture.db.select({ id: schema.templates.id }).from(schema.templates).where(eq(schema.templates.handle, "kit")) as [{ id: string }];
  const shown = store.workspaces.get(`template-${templateId}`)!;
  expect(subtreeOf(store.snapshots.get(shown.head)!, "kit/assets/data.bin")).toMatchObject({ kind: "file", size_bytes: 300_000 });
  await runTemplatePass(fixture.context);
  for (const [handle, id] of [["work", universes.work], ["lab", universes.lab]] as const) {
    const universe = runtime.get(id)!;
    expect(await entriesOf(handle, "kit")).toEqual([{ kind: "workspace", resourceId: "kit", outcome: "created" }]);
    expect(universe.workspaces.get("kit")).toMatchObject({ displayName: "Kit" });
    expect(manifestsEqual(universe.snapshots.get(universe.workspaces.get("kit")!.head)!, manifest)).toBe(true);
    for (const leaf of workspaceLeaves(files)) expect(universe.bytes.get(leaf.blobRef)).toEqual(leaf.bytes);
  }
  // An apply only reads the store.
  const applied = requests.findIndex(request => request.operation === "blobs/upload");
  expect(requests.slice(applied).filter(request => request.universe === storeId && !["vfs/snapshots/read", "blobs/read"].includes(request.operation))).toEqual([]);

  // Applied again unchanged: nothing is copied or written.
  requests = [];
  await fixture.request("/templates/kit/apply", "POST", {});
  await runTemplatePass(fixture.context);
  expect(writes("blobs/upload")).toEqual([]);
  expect(writes("vfs/workspaces/update")).toEqual([]);
  expect(await entriesOf("work", "kit")).toEqual([{ kind: "workspace", resourceId: "kit", outcome: "unchanged" }]);

  // Deleted, the template's store workspace goes; its snapshot stays.
  expect((await fixture.request("/templates/kit", "DELETE", { unlink: true })).status).toBe(200);
  expect(store.workspaces.has(`template-${templateId}`)).toBe(false);
  expect(store.snapshots.has(snapshotRef)).toBe(true);
});

it("never creates the template store for a template without snapshots", async () => {
  await fixture.asUser("owner", true);
  expect((await putTemplate("tools", { content: tools, rules: [required("a")] })).status).toBe(200);
  expect((await fixture.request("/templates/tools", "DELETE", {})).status).toBe(200);
  expect(writes("deployment/universes/create")).toEqual([]);
  expect(runtime.has(TEMPLATE_STORE_UNIVERSE_ID)).toBe(false);
});
