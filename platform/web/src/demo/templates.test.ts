import { expect, it } from "vitest";
import { UNIVERSE_ICONS, UNIVERSE_ICON_COLORS, type PlatformOperationResult } from "@lightspeed-ai/platform-shared";
import type { McpServer, ModelDefaults, ProfileDocument, WorkspaceRow, WorkspaceTree } from "@/api";
import { createDemoStore } from "./fixtures";
import { SOFTWARE_FACTORY_UNIVERSE_ID } from "./fixtures/software-factory";
import { TECHNICAL_SUPPORT_UNIVERSE_ID } from "./fixtures/technical-support";
import { createDemoRouter } from "./router";

async function boot(catalogue = false) {
  const store = createDemoStore({ catalogue });
  const app = createDemoRouter(store);
  const call = async (method: string, path: string, body?: unknown) => {
    const response = await app.fetch(new Request(`http://demo.local${path}`, {
      method,
      headers: body !== undefined ? { "content-type": "application/json" } : undefined,
      body: body !== undefined ? JSON.stringify(body) : undefined,
    }));
    const text = await response.text();
    return { status: response.status, json: text ? (JSON.parse(text) as unknown) : null };
  };
  return { store, call };
}

type UniverseTemplates = PlatformOperationResult<"platform/universes/templates/read">;
type TemplateList = PlatformOperationResult<"platform/templates/list">;
type TemplateRead = PlatformOperationResult<"platform/templates/read">;
type TemplatePut = PlatformOperationResult<"platform/templates/put">;
type TemplateDelete = PlatformOperationResult<"platform/templates/delete">;
type UniversePut = PlatformOperationResult<"platform/universes/templates/put">;
type UniverseVaults = PlatformOperationResult<"platform/universes/vaults/read">;

const templatesOf = (universeId: string) => `/api/v1/platform/universes/${universeId}/templates`;
const ui = (universeId: string) => `/api/ui/universes/${universeId}`;
const MANAGED = { code: "managedByTemplate" };

it("copies the required starter kit into every universe and lists both templates", async () => {
  const { store, call } = await boot();
  const list = (await call("GET", "/api/v1/platform/templates")).json as TemplateList;
  expect(list.templates.map((template) => [template.handle, template.linkCount, template.incompleteCount, template.rules[0]!.starter])).toEqual([
    ["starter", store.universes.size, 0, true],
    ["sentry", 1, 0, false],
  ]);
  const factory = (await call("GET", templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID))).json as UniverseTemplates;
  expect(factory.templates.map((entry) => [entry.handle, entry.mode, entry.starter, entry.linked, entry.link?.status])).toEqual([
    ["starter", "required", true, true, "copied"],
    ["sentry", "offered", false, false, undefined],
  ]);
  // Each seeded universe got the starter kit as a new one does: the copy wrote its default model.
  expect(factory.templates[0]!.link!.report!.entries.map((entry) => [entry.kind, entry.resourceId, entry.outcome])).toEqual([
    ["modelDefault", "agentRun", "created"],
    ["mcpServer", "lightspeed-docs", "created"],
    ["profile", "starter", "created"],
  ]);
  // A copy is the universe's own: nothing is managed, and it can be edited.
  expect(factory.resources).toEqual([]);
  const servers = (await call("GET", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers`)).json as McpServer[];
  expect(servers.some((server) => server.serverId === "lightspeed-docs")).toBe(true);
  const profile = (await call("GET", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/profiles/starter`)).json as ProfileDocument;
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/profiles/starter`, { ...profile, description: "Ours now" })).status).toBe(200);
  const support = (await call("GET", templatesOf(TECHNICAL_SUPPORT_UNIVERSE_ID))).json as UniverseTemplates;
  expect(support.resources.map((resource) => [resource.kind, resource.resourceId, resource.templateHandle])).toEqual([["mcpServer", "sentry", "sentry"]]);
  const read = (await call("GET", "/api/v1/platform/templates/starter")).json as TemplateRead;
  expect(read.template.content.mcpServers).toHaveLength(1);
  expect(read.links).toHaveLength(store.universes.size);
});

it("gives a new universe its required starter copy as it is created", async () => {
  const { call } = await boot();
  const created = await call("POST", "/api/ui/universes", { name: "Fresh", handle: "fresh" });
  const universeId = (created.json as { id: string }).id;
  const read = (await call("GET", templatesOf(universeId))).json as UniverseTemplates;
  expect(read.templates[0]).toMatchObject({ handle: "starter", linked: true, starter: true, link: { status: "copied", upToDate: true } });
  const defaults = (await call("GET", `${ui(universeId)}/models/defaults`)).json as ModelDefaults;
  expect(defaults.agentRun).toMatchObject({ model: "claude-opus-5" });
  // The copied default is the universe's to change.
  expect((await call("PUT", `${ui(universeId)}/models/defaults`, { slot: "agentRun", model: null, expectedRevision: defaults.revision })).status).toBe(200);
});

it("installs an offered template after a dry run, locks what it manages, and uninstalls or unlinks it", async () => {
  const { store, call } = await boot();
  const universe = store.universe(SOFTWARE_FACTORY_UNIVERSE_ID)!;
  const path = templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID);
  // Someone set up a server under the template's id by hand.
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`, {
    serverId: "sentry", serverUrl: "https://sentry.example/mcp", defaultServerLabel: "sentry",
  })).status).toBe(200);

  const dry = (await call("PUT", path, { templates: [{ template: "sentry" }], dryRun: true })).json as UniversePut;
  expect(dry.changes).toEqual([expect.objectContaining({ templateHandle: "sentry", link: "added", dependents: [], entries: [{ kind: "mcpServer", resourceId: "sentry", action: "skip", heldByTemplate: null }] })]);
  expect(universe.templateChoices.size).toBe(0);
  const takeOverPlan = (await call("PUT", path, { templates: [{ template: "sentry", takeOver: true }], dryRun: true })).json as UniversePut;
  expect(takeOverPlan.changes[0]!.entries).toEqual([{ kind: "mcpServer", resourceId: "sentry", action: "takeOver" }]);

  const linked = (await call("PUT", path, { templates: [{ template: "sentry" }] })).json as UniversePut;
  expect(linked.templates.find((entry) => entry.handle === "sentry")).toMatchObject({ linked: true, link: { status: "incomplete" } });
  expect(universe.mcpServers.get("sentry")!.serverUrl).toBe("https://sentry.example/mcp");

  // Taking over replaces the hand-made server and records it as managed.
  const taken = (await call("PUT", path, { templates: [{ template: "sentry", takeOver: true }] })).json as UniversePut;
  expect(taken.templates.find((entry) => entry.handle === "sentry")).toMatchObject({ takeOver: true, link: { status: "applied" } });
  const server = universe.mcpServers.get("sentry")!;
  expect(server.serverUrl).toBe("https://mcp.sentry.demo/mcp");
  expect(universe.templateResources.some((row) => row.resourceId === "sentry")).toBe(true);

  // Managed: neither changed nor deleted in the universe; a put that changes
  // only the status (as a sign-in writes) still lands.
  const edit = await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`, { ...server, description: "Edited here" });
  expect(edit).toMatchObject({ status: 409, json: { ...MANAGED, templateHandle: "sentry", error: "MCP server sentry is managed by the template sentry; change it in the template." } });
  expect((await call("DELETE", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`)).status).toBe(409);
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`, { ...server, status: "unverified" })).status).toBe(200);
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`, { ...universe.mcpServers.get("sentry")!, status: "disabled" })).status).toBe(409);

  // A required template cannot be listed.
  expect((await call("PUT", path, { templates: [{ template: "starter" }] })).status).toBe(400);

  // Uninstalling lists what goes, then removes it.
  const uninstall = (await call("PUT", path, { templates: [], dryRun: true })).json as UniversePut;
  expect(uninstall.changes).toEqual([expect.objectContaining({ templateHandle: "sentry", link: "removed", entries: [{ kind: "mcpServer", resourceId: "sentry", action: "remove" }] })]);
  expect((await call("PUT", path, { templates: [] })).status).toBe(200);
  expect(universe.mcpServers.has("sentry")).toBe(false);
  expect(universe.templateLinks.has("template-sentry")).toBe(false);

  // Installed again and then unlinked, the server stays as a local, editable copy.
  expect((await call("PUT", path, { templates: [{ template: "sentry" }] })).status).toBe(200);
  expect(universe.mcpServers.has("sentry")).toBe(true);
  expect((await call("PUT", path, { templates: [], unlink: ["starter"] })).status).toBe(400);
  const unlinkPlan = (await call("PUT", path, { templates: [], unlink: ["sentry"], dryRun: true })).json as UniversePut;
  expect(unlinkPlan.changes).toEqual([expect.objectContaining({ templateHandle: "sentry", link: "unlinked", entries: [] })]);
  expect((await call("PUT", path, { templates: [], unlink: ["sentry"] })).status).toBe(200);
  expect(universe.mcpServers.has("sentry")).toBe(true);
  expect(universe.templateResources.some((row) => row.resourceId === "sentry")).toBe(false);
  expect((await call("DELETE", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/sentry`)).status).toBe(200);
});

it("removes an entry the template drops, and on delete uninstalls everywhere unless it unlinks", async () => {
  const { store, call } = await boot();
  const support = store.universe(TECHNICAL_SUPPORT_UNIVERSE_ID)!;
  const read = (await call("GET", "/api/v1/platform/templates/sentry")).json as TemplateRead;
  const server = read.template.content.mcpServers![0]!;
  const content = { ...read.template.content, mcpServers: [{ ...server, serverId: "sentry-issues" }] };
  // A rename is a removal and a creation.
  const dry = (await call("PUT", "/api/v1/platform/templates/sentry", { content, dryRun: true })).json as TemplatePut;
  expect(dry.changes).toEqual([expect.objectContaining({ handle: support.universe.handle, link: "kept", entries: [
    { kind: "mcpServer", resourceId: "sentry-issues", action: "create" },
    { kind: "mcpServer", resourceId: "sentry", action: "remove" },
  ] })]);
  expect((await call("PUT", "/api/v1/platform/templates/sentry", { content })).status).toBe(200);
  expect([support.mcpServers.has("sentry"), support.mcpServers.has("sentry-issues")]).toEqual([false, true]);
  const link = ((await call("GET", templatesOf(TECHNICAL_SUPPORT_UNIVERSE_ID))).json as UniverseTemplates).templates.find((entry) => entry.handle === "sentry")!.link!;
  expect(link).toMatchObject({ status: "applied", upToDate: true });
  expect(link.report!.entries).toContainEqual({ kind: "mcpServer", resourceId: "sentry", outcome: "removed" });

  // Deleting with unlink leaves the resources as local copies.
  const unlinking = (await call("DELETE", "/api/v1/platform/templates/sentry", { unlink: true, dryRun: true })).json as TemplateDelete;
  expect(unlinking.changes.map((change) => change.link)).toEqual(["unlinked"]);
  expect((await call("DELETE", "/api/v1/platform/templates/sentry", { unlink: true })).status).toBe(200);
  expect(store.templates.has("template-sentry")).toBe(false);
  expect(support.mcpServers.has("sentry-issues")).toBe(true);
  expect(support.templateResources).toEqual([]);

  // Deleting otherwise uninstalls: what the template manages is removed,
  // while a starter copy stays.
  expect((await call("PUT", "/api/v1/platform/templates/tracker", {
    content: { mcpServers: [{ serverId: "tracker", serverUrl: "https://mcp.tracker.demo/mcp", defaultServerLabel: "tracker" }] },
    rules: [{ scope: "deployment", mode: "required" }],
  })).status).toBe(201);
  expect(support.mcpServers.has("tracker")).toBe(true);
  const deleting = (await call("DELETE", "/api/v1/platform/templates/tracker", { dryRun: true })).json as TemplateDelete;
  expect(deleting.changes.every((change) => change.link === "removed" && change.entries[0]?.action === "remove")).toBe(true);
  expect((await call("DELETE", "/api/v1/platform/templates/tracker")).status).toBe(200);
  expect(support.mcpServers.has("tracker")).toBe(false);
  const starter = (await call("DELETE", "/api/v1/platform/templates/starter", { dryRun: true })).json as TemplateDelete;
  expect(starter.changes.every((change) => change.link === "unlinked")).toBe(true);
  expect((await call("DELETE", "/api/v1/platform/templates/starter")).status).toBe(200);
  expect(support.mcpServers.has("lightspeed-docs")).toBe(true);
});

it("refuses template administration to everyone but Platform Admins", async () => {
  const { store, call } = await boot();
  store.currentUser.role = "user";
  expect((await call("GET", "/api/v1/platform/templates")).status).toBe(403);
  expect((await call("PUT", "/api/v1/platform/templates/new-one", { content: {} })).status).toBe(403);
  // A member of a universe the template reaches may still read it, without its links.
  const read = await call("GET", "/api/v1/platform/templates/starter");
  expect(read.status).toBe(200);
  expect((read.json as TemplateRead).links).toEqual([]);
});

it("locks a managed model default and credential, and replaces a change made outside the Platform", async () => {
  const { store, call } = await boot();
  const created = await call("POST", "/api/ui/universes", { name: "Fresh", handle: "fresh" });
  const universeId = (created.json as { id: string }).id;
  const universe = store.universe(universeId)!;
  const model = { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" };
  const content = { modelDefaults: { speechToText: model }, credentials: [{ credentialId: "docs-token", displayName: "Docs token", audience: "https://docs.lightspeed.demo" }] };
  expect((await call("PUT", "/api/v1/platform/templates/kit", { content, rules: [{ scope: "deployment", mode: "required" }] })).status).toBe(201);

  // The universe cannot change or revoke them; setting the credential's value stays open.
  const defaults = (await call("GET", `${ui(universeId)}/models/defaults`)).json as ModelDefaults;
  const put = await call("PUT", `${ui(universeId)}/models/defaults`, { slot: "speechToText", model: null, expectedRevision: defaults.revision });
  expect(put).toMatchObject({ status: 409, json: { ...MANAGED, templateHandle: "kit" } });
  expect((await call("DELETE", `${ui(universeId)}/secrets/credentials/docs-token`)).json).toMatchObject(MANAGED);
  expect((await call("POST", `${ui(universeId)}/secrets/credentials/docs-token/replace`, { secret: "s3cret" })).status).toBe(200);

  // A change made outside the Platform is replaced at the next apply.
  universe.modelDefaults = { ...universe.modelDefaults, speechToText: { ...model, model: "claude-opus-5-5" } };
  universe.secrets.credentials.find((credential) => credential.credentialId === "docs-token")!.displayName = "Renamed here";
  expect((await call("POST", `${templatesOf(universeId)}/apply`, {})).status).toBe(200);
  expect(universe.modelDefaults.speechToText).toEqual(model);
  expect(universe.secrets.credentials.find((credential) => credential.credentialId === "docs-token")!.displayName).toBe("Docs token");
  const entry = () => call("GET", templatesOf(universeId)).then((response) => (response.json as UniverseTemplates).templates.find((candidate) => candidate.handle === "kit")!);
  const report = (await entry()).link!.report!;
  expect(report.entries).toContainEqual({ kind: "modelDefault", resourceId: "speechToText", outcome: "updated", message: "Changed outside the Platform; replaced." });
  expect(report.entries).toContainEqual({ kind: "credential", resourceId: "docs-token", outcome: "updated", message: "Changed outside the Platform; replaced." });

  // Applied again with nothing changed, both are unchanged.
  expect((await call("POST", `${templatesOf(universeId)}/apply`, {})).status).toBe(200);
  expect((await entry()).link!.report!.entries.map((outcome) => outcome.outcome)).toEqual(["unchanged", "unchanged"]);
});

it("skips a model default the universe set itself, even to the template's model", async () => {
  const { store, call } = await boot();
  const created = await call("POST", "/api/ui/universes", { name: "Fresh", handle: "fresh" });
  const universeId = (created.json as { id: string }).id;
  const model = { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" };
  const content = { modelDefaults: { speechToText: model } };
  // The universe already has the model the new template declares, set by hand.
  const universe = store.universe(universeId)!;
  universe.modelDefaults = { ...universe.modelDefaults, speechToText: { ...model } };
  expect((await call("PUT", "/api/v1/platform/templates/speech", { content, rules: [{ scope: "deployment", mode: "required" }] })).status).toBe(201);
  const link = ((await call("GET", templatesOf(universeId))).json as UniverseTemplates).templates.find((entry) => entry.handle === "speech")!.link!;
  expect(link.status).toBe("incomplete");
  expect(link.report!.entries).toEqual([expect.objectContaining({ kind: "modelDefault", resourceId: "speechToText", outcome: "skipped", heldByTemplate: null })]);
});

it("takes over only when the most specific required rule says so", async () => {
  const { store, call } = await boot();
  const universe = store.universe(SOFTWARE_FACTORY_UNIVERSE_ID)!;
  const organization = store.organizations.get(universe.universe.organizationId!)!;
  // A server under the template's id, made by hand.
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/mcp-servers/tracker`, {
    serverId: "tracker", serverUrl: "https://tracker.example/mcp", defaultServerLabel: "tracker",
  })).status).toBe(200);
  const content = { mcpServers: [{ serverId: "tracker", serverUrl: "https://mcp.tracker.demo/mcp", defaultServerLabel: "tracker" }] };
  const rules = [
    { scope: "deployment", mode: "required", takeOver: true },
    { scope: "organization", organization: organization.handle, mode: "required", takeOver: false },
  ];
  expect((await call("PUT", "/api/v1/platform/templates/tracker", { content, rules })).status).toBe(201);
  const entry = ((await call("GET", templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID))).json as UniverseTemplates).templates.find((candidate) => candidate.handle === "tracker")!;
  // The organization's rule wins and does not take over.
  expect(entry).toMatchObject({ scope: "organization", takeOver: false, link: { status: "incomplete" } });
  expect(universe.mcpServers.get("tracker")!.serverUrl).toBe("https://tracker.example/mcp");
});

it("adds an offered starter as a copy, adds it again for what is missing, and switches between managed and starter", async () => {
  const { store, call } = await boot();
  const universe = store.universe(SOFTWARE_FACTORY_UNIVERSE_ID)!;
  const path = templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID);
  const content = { profiles: [{ profileId: "reviewer", displayName: "Reviewer" }, { profileId: "writer", displayName: "Writer" }] };
  // A starter never takes over.
  expect((await call("PUT", "/api/v1/platform/templates/roles", { content, rules: [{ scope: "deployment", mode: "required", starter: true, takeOver: true }] })).status).toBe(400);
  expect((await call("PUT", "/api/v1/platform/templates/roles", { content, rules: [{ scope: "deployment", mode: "offered", starter: true }] })).status).toBe(201);
  expect((await call("PUT", `${ui(SOFTWARE_FACTORY_UNIVERSE_ID)}/profiles/writer`, { profileId: "writer", displayName: "Our writer" })).status).toBe(200);

  const dry = (await call("PUT", path, { templates: [{ template: "roles" }], dryRun: true })).json as UniversePut;
  expect(dry.changes).toEqual([expect.objectContaining({ link: "copied", entries: [
    { kind: "profile", resourceId: "reviewer", action: "create" },
    { kind: "profile", resourceId: "writer", action: "present" },
  ] })]);
  const added = (await call("PUT", path, { templates: [{ template: "roles" }] })).json as UniversePut;
  expect(added.templates.find((entry) => entry.handle === "roles")).toMatchObject({ starter: true, linked: true, link: { status: "copied" } });
  expect((universe.profiles.get("writer") as ProfileDocument).displayName).toBe("Our writer");
  expect(universe.templateResources.some((row) => row.resourceId === "reviewer")).toBe(false);

  // A template change does not reach the copy; adding it again creates only what is missing.
  universe.profiles.delete("reviewer");
  expect((await call("POST", "/api/v1/platform/templates/roles/apply")).json).toEqual({ links: 0 });
  expect(universe.profiles.has("reviewer")).toBe(false);
  expect((await call("POST", `${path}/apply`, { template: "roles" })).status).toBe(200);
  const again = ((await call("GET", path)).json as UniverseTemplates).templates.find((entry) => entry.handle === "roles")!.link!;
  expect(again.report!.entries.map((entry) => [entry.resourceId, entry.outcome])).toEqual([["reviewer", "created"], ["writer", "present"]]);

  // Switched to managed, the template installs over the copies, which collide.
  expect((await call("PUT", "/api/v1/platform/templates/roles", { rules: [{ scope: "deployment", mode: "offered" }] })).status).toBe(200);
  const installed = ((await call("GET", path)).json as UniverseTemplates).templates.find((entry) => entry.handle === "roles")!;
  expect(installed).toMatchObject({ starter: false, link: { status: "incomplete" } });
  expect(installed.link!.report!.entries.map((entry) => entry.outcome)).toEqual(["skipped", "skipped"]);

  // Switched back, the install is unlinked and counts as copied.
  expect((await call("PUT", "/api/v1/platform/templates/sentry", { rules: [{ scope: "deployment", mode: "offered", starter: true }] })).status).toBe(200);
  const support = store.universe(TECHNICAL_SUPPORT_UNIVERSE_ID)!;
  expect(support.templateLinks.get("template-sentry")).toMatchObject({ status: "copied", starter: true });
  expect(support.templateResources).toEqual([]);
  expect(support.mcpServers.has("sentry")).toBe(true);
});

async function freshUniverse(call: Awaited<ReturnType<typeof boot>>["call"]) {
  const created = await call("POST", "/api/ui/universes", { name: "Fresh", handle: "fresh" });
  return (created.json as { id: string }).id;
}

const docsWorkspace = {
  workspaceId: "team-docs", displayName: "Team docs", contents: "managed" as const,
  files: [
    { path: "guides/style.md", content: "Write in plain English.\n" },
    { path: "skills/review", directory: [{ path: "SKILL.md", content: "# Review\n" }, { path: "bin/run.sh", contentBase64: btoa("#!/bin/sh\n"), executable: true }] },
  ],
};

it("keeps a managed workspace read-only, replaces its files on a change, and deletes it on uninstall", async () => {
  const { store, call } = await boot();
  const universeId = await freshUniverse(call);
  const universe = store.universe(universeId)!;
  const put = (await call("PUT", "/api/v1/platform/templates/docs", { content: { workspaces: [docsWorkspace] }, rules: [{ scope: "deployment", mode: "required" }] })).json as TemplatePut;
  expect(put.template!.entryCount).toBe(1);
  const read = () => call("GET", templatesOf(universeId)).then((response) => (response.json as UniverseTemplates));
  const report = async () => (await read()).templates.find((candidate) => candidate.handle === "docs")!.link!.report!.entries;
  expect(await report()).toEqual([{ kind: "workspace", resourceId: "team-docs", outcome: "created" }]);
  expect((await read()).resources).toEqual([expect.objectContaining({ kind: "workspace", resourceId: "team-docs", contents: "managed", templateHandle: "docs" })]);
  const tree = () => call("GET", `${ui(universeId)}/workspaces/team-docs/tree`).then((response) => response.json as WorkspaceTree);
  const head = await tree();
  expect(head.workspace).toMatchObject({ displayName: "Team docs", files: 3 });
  expect(head.manifest.root.entries.skills).toMatchObject({ kind: "directory", entries: { review: { kind: "directory", entries: { bin: { entries: { "run.sh": { executable: true } } } } } } });

  // Nothing in it is written, and it is neither renamed nor deleted.
  const revision = head.workspace.revision;
  expect((await call("DELETE", `${ui(universeId)}/workspaces/team-docs/files/skills/review/SKILL.md?expectedRevision=${revision}`)).json).toMatchObject({ ...MANAGED, templateHandle: "docs" });
  expect((await call("PUT", `${ui(universeId)}/workspaces/team-docs/files/notes/todo.md`, { contentText: "Ours", expectedRevision: revision })).json).toMatchObject(MANAGED);
  expect((await call("POST", `${ui(universeId)}/workspaces/team-docs/move`, { path: "guides", destination: "old-guides", expectedRevision: revision })).status).toBe(409);
  expect((await call("PATCH", `${ui(universeId)}/workspaces/team-docs`, { displayName: "Ours", expectedRevision: revision })).json).toMatchObject(MANAGED);
  expect((await call("DELETE", `${ui(universeId)}/workspaces/team-docs`)).json).toMatchObject(MANAGED);

  // A profile attaches it with read access only.
  const attach = (access: string) => ({ profileId: "reader", config: { features: { vfs: { workspaces: [{ path: "/docs", workspaceId: "team-docs", access }] } } } });
  expect((await call("PUT", `${ui(universeId)}/profiles/reader`, attach("edit"))).json).toMatchObject({ ...MANAGED, templateHandle: "docs" });
  expect((await call("PUT", `${ui(universeId)}/profiles/reader`, attach("read"))).status).toBe(200);

  // Applied again with nothing changed, it is unchanged; a changed file
  // replaces the head.
  expect((await call("POST", `${templatesOf(universeId)}/apply`, {})).status).toBe(200);
  expect((await report()).map((outcome) => outcome.outcome)).toEqual(["unchanged"]);
  const dry = (await call("PUT", "/api/v1/platform/templates/docs", { content: { workspaces: [{ ...docsWorkspace, files: [docsWorkspace.files[0]!] }] }, dryRun: true })).json as TemplatePut;
  expect(dry.changes.find((change) => change.universeId === universeId)!.entries).toEqual([{ kind: "workspace", resourceId: "team-docs", action: "update" }]);
  expect((await call("PUT", "/api/v1/platform/templates/docs", { content: { workspaces: [{ ...docsWorkspace, files: [docsWorkspace.files[0]!] }] } })).status).toBe(200);
  expect(Object.keys((await tree()).manifest.root.entries)).toEqual(["guides"]);
  expect((await report()).map((outcome) => outcome.outcome)).toEqual(["updated"]);

  // Uninstalled, the workspace is deleted.
  const deleting = (await call("DELETE", "/api/v1/platform/templates/docs", { dryRun: true })).json as TemplateDelete;
  expect(deleting.changes.find((change) => change.universeId === universeId)!.entries).toEqual([{ kind: "workspace", resourceId: "team-docs", action: "remove" }]);
  expect((await call("DELETE", "/api/v1/platform/templates/docs")).status).toBe(200);
  expect(universe.workspaces.has("team-docs")).toBe(false);
  expect(universe.templateResources).toEqual([]);
});

it("seeds an open workspace once, leaves its files to the universe, and releases it on uninstall", async () => {
  const { store, call } = await boot();
  const universeId = await freshUniverse(call);
  const universe = store.universe(universeId)!;
  const notes = { workspaceId: "notes", displayName: "Notes", files: [{ path: "README.md", content: "Notes for this project.\n" }] };
  expect((await call("PUT", "/api/v1/platform/templates/notes", { content: { workspaces: [notes] }, rules: [{ scope: "deployment", mode: "required" }] })).status).toBe(201);
  const read = () => call("GET", templatesOf(universeId)).then((response) => (response.json as UniverseTemplates));
  const report = async () => (await read()).templates.find((candidate) => candidate.handle === "notes")!.link!.report!.entries;
  expect((await read()).resources).toEqual([expect.objectContaining({ kind: "workspace", resourceId: "notes", contents: "open" })]);
  const tree = () => call("GET", `${ui(universeId)}/workspaces/notes/tree`).then((response) => response.json as WorkspaceTree);
  const seeded = await tree();
  expect(Object.keys(seeded.manifest.root.entries)).toEqual(["README.md"]);

  // Its files are written freely; the workspace is neither renamed nor deleted.
  const saved = await call("PUT", `${ui(universeId)}/workspaces/notes/files/todo.md`, { contentText: "Ours", expectedRevision: seeded.workspace.revision });
  expect(saved.status).toBe(200);
  const revision = (saved.json as { workspace: WorkspaceRow }).workspace.revision;
  expect((await call("PATCH", `${ui(universeId)}/workspaces/notes`, { displayName: "Ours", expectedRevision: revision })).json).toMatchObject({ ...MANAGED, templateHandle: "notes" });
  expect((await call("DELETE", `${ui(universeId)}/workspaces/notes`)).json).toMatchObject(MANAGED);
  expect((await call("PUT", `${ui(universeId)}/profiles/writer`, { profileId: "writer", config: { features: { vfs: { workspaces: [{ path: "/notes", workspaceId: "notes", access: "edit" }] } } } })).status).toBe(200);

  // Changed seed files do not touch the head.
  expect((await call("PUT", "/api/v1/platform/templates/notes", { content: { workspaces: [{ ...notes, files: [{ path: "README.md", content: "New seed.\n" }] }] } })).status).toBe(200);
  expect((await report()).map((outcome) => outcome.outcome)).toEqual(["unchanged"]);
  expect(Object.keys((await tree()).manifest.root.entries).sort()).toEqual(["README.md", "todo.md"]);

  // Uninstalled, it is released: it stays, with what was written into it.
  const deleting = (await call("DELETE", "/api/v1/platform/templates/notes", { dryRun: true })).json as TemplateDelete;
  expect(deleting.changes.find((change) => change.universeId === universeId)!.entries).toEqual([{ kind: "workspace", resourceId: "notes", action: "release" }]);
  expect((await call("DELETE", "/api/v1/platform/templates/notes")).status).toBe(200);
  expect(Object.keys((await tree()).manifest.root.entries).sort()).toEqual(["README.md", "todo.md"]);
  expect(universe.templateResources).toEqual([]);
  expect((await call("DELETE", `${ui(universeId)}/workspaces/notes`)).status).toBe(200);
});

it("replaces an open workspace's files when it turns managed, and fails a template profile that edits it", async () => {
  const { store, call } = await boot();
  const universeId = await freshUniverse(call);
  const open = { ...docsWorkspace, contents: "open" as const };
  expect((await call("PUT", "/api/v1/platform/templates/docs", { content: { workspaces: [open] }, rules: [{ scope: "deployment", mode: "required" }] })).status).toBe(201);
  const tree = () => call("GET", `${ui(universeId)}/workspaces/team-docs/tree`).then((response) => response.json as WorkspaceTree);
  const before = await tree();
  expect((await call("PUT", `${ui(universeId)}/workspaces/team-docs/files/notes/todo.md`, { contentText: "Ours", expectedRevision: before.workspace.revision })).status).toBe(200);

  const profile = { profileId: "editor", config: { features: { vfs: { workspaces: [{ path: "/docs", workspaceId: "team-docs", access: "edit" }] } } } };
  const managed = { workspaces: [docsWorkspace], profiles: [profile] };
  const dry = (await call("PUT", "/api/v1/platform/templates/docs", { content: { workspaces: [docsWorkspace] }, dryRun: true })).json as TemplatePut;
  expect(dry.changes.find((change) => change.universeId === universeId)!.entries).toEqual([
    { kind: "workspace", resourceId: "team-docs", action: "update", message: expect.stringContaining("replaced") },
  ]);
  expect((await call("PUT", "/api/v1/platform/templates/docs", { content: managed })).status).toBe(200);
  expect(Object.keys((await tree()).manifest.root.entries).sort()).toEqual(["guides", "skills"]);
  const link = ((await call("GET", templatesOf(universeId))).json as UniverseTemplates).templates.find((candidate) => candidate.handle === "docs")!.link!;
  expect(link.status).toBe("incomplete");
  expect(link.report!.entries).toEqual([
    expect.objectContaining({ kind: "workspace", resourceId: "team-docs", outcome: "updated" }),
    { kind: "profile", resourceId: "editor", outcome: "failed", message: "attaches the managed workspace team-docs with edit; managed workspaces are read-only" },
  ]);
  expect(store.universe(universeId)!.profiles.has("editor")).toBe(false);
});

it("attaches the shared vaults a template lists while it is installed, where the vault's rules allow", async () => {
  const { call } = await boot();
  const path = templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID);
  const vaultsOf = () => call("GET", `/api/v1/platform/universes/${SOFTWARE_FACTORY_UNIVERSE_ID}/vaults`).then((response) => (response.json as UniverseVaults).vaults);
  for (const handle of ["analyst-keys", "finance-keys"]) expect((await call("POST", "/api/ui/admin/vaults", { handle })).status).toBe(201);
  expect((await call("PUT", "/api/v1/platform/vaults/analyst-keys/rules", { rules: [{ scope: "deployment", mode: "offered" }] })).status).toBe(200);
  expect((await call("PUT", "/api/v1/platform/templates/warehouse", {
    content: { vaults: ["analyst-keys", "finance-keys"] }, rules: [{ scope: "deployment", mode: "offered" }],
  })).status).toBe(201);

  const dry = (await call("PUT", path, { templates: [{ template: "warehouse" }], dryRun: true })).json as UniversePut;
  expect(dry.changes[0]!.entries).toEqual([
    { kind: "vault", resourceId: "analyst-keys", action: "attach" },
    { kind: "vault", resourceId: "finance-keys", action: "skip", heldByTemplate: null, message: "not offered to this universe by the vault's rules" },
  ]);
  const installed = (await call("PUT", path, { templates: [{ template: "warehouse" }] })).json as UniversePut;
  const link = installed.templates.find((entry) => entry.handle === "warehouse")!.link!;
  expect(link.status).toBe("incomplete");
  expect(link.report!.entries).toEqual([
    { kind: "vault", resourceId: "analyst-keys", outcome: "created" },
    { kind: "vault", resourceId: "finance-keys", outcome: "skipped", message: "not offered to this universe by the vault's rules" },
  ]);
  expect(await vaultsOf()).toEqual([expect.objectContaining({
    handle: "analyst-keys", chosen: false, attached: true, position: 1,
    templates: [{ templateId: expect.any(String), handle: "warehouse", displayName: null }],
  })]);

  // Uninstalled, the vault is detached; unlinked, it becomes the universe's own choice.
  expect((await call("PUT", path, { templates: [] })).status).toBe(200);
  expect(await vaultsOf()).toEqual([expect.objectContaining({ handle: "analyst-keys", attached: false, templates: [] })]);
  expect((await call("PUT", path, { templates: [{ template: "warehouse" }] })).status).toBe(200);
  expect((await call("PUT", path, { templates: [], unlink: ["warehouse"] })).status).toBe(200);
  expect(await vaultsOf()).toEqual([expect.objectContaining({ handle: "analyst-keys", chosen: true, attached: true, templates: [] })]);
});

it("seeds a catalogue whose templates each show an illustration and whose installs show every state", async () => {
  const { call } = await boot(true);
  const list = (await call("GET", "/api/v1/platform/templates")).json as TemplateList;
  expect(list.templates.length).toBeGreaterThan(10);
  // Only the GitHub install is meant to collide with something a universe has.
  expect(list.templates.filter((template) => template.incompleteCount > 0).map((template) => template.handle)).toEqual(["github-engineering"]);
  for (const template of list.templates) {
    expect(UNIVERSE_ICONS, template.handle).toContain(template.metadata.icon);
    expect(UNIVERSE_ICON_COLORS, template.handle).toContain(template.metadata.iconColor);
  }
  const factory = (await call("GET", templatesOf(SOFTWARE_FACTORY_UNIVERSE_ID))).json as UniverseTemplates;
  const status = (handle: string) => factory.templates.find((entry) => entry.handle === handle)?.link?.status;
  expect(status("starter")).toBe("copied");
  expect(status("security-baseline")).toBe("applied");
  expect(status("release-notes")).toBe("copied");
  // The factory has a GitHub server of its own, which the template leaves alone.
  expect(status("github-engineering")).toBe("incomplete");
  expect(factory.templates.find((entry) => entry.handle === "github-engineering")?.link?.report?.entries)
    .toContainEqual(expect.objectContaining({ kind: "mcpServer", resourceId: "github", outcome: "skipped" }));
  expect(factory.templates.filter((entry) => !entry.linked).length).toBeGreaterThan(5);
  const vaults = ((await call("GET", `/api/v1/platform/universes/${SOFTWARE_FACTORY_UNIVERSE_ID}/vaults`)).json as UniverseVaults).vaults;
  expect(vaults.filter((entry) => entry.attached).map((entry) => [entry.handle, entry.position])).toEqual([
    ["team-keys", 1], ["eu-models", 2], ["github-apps", 3], ["platform-defaults", 4],
  ]);
});
