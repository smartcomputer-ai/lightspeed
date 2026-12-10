import { expect, it } from "vitest";
import { templateBlobRef, type TemplateManifest } from "@lightspeed-ai/platform-shared";
import {
  absentKinds, canonicalJson, contentHash, credentialMatches, decideCopy, decideEntry, declaredContents, documentReach, droppedRows, editAttachments, entryCount, inRemovalOrder, linkOrder,
  linkStatus, missingVaults, planDependents, removalOf, retryDelayMs, rowContents, sha256, stageEntries, templateEntries, templateReach, withCarriedSignIn,
  type LiveState, type OwnershipRow, type TemplateEntry, type TemplateRule,
} from "./template-plan.js";

const mine = "template-mine";
const other = "template-other";
const handles = (templateId: string) => ({ [mine]: "mine", [other]: "other" })[templateId] ?? templateId;
const server = (body: Record<string, unknown> = {}) => templateEntries({ mcpServers: [{ serverId: "warehouse", serverUrl: "https://mcp.example.com", defaultServerLabel: "warehouse", ...body }] })[0]!;
const row = (entry: TemplateEntry, fields: Partial<OwnershipRow> = {}): OwnershipRow => ({ kind: entry.kind, resourceId: entry.resourceId, templateId: mine, entryHash: entry.hash, revision: 3, ...fields });

it("writes canonical JSON with sorted keys at every depth and no undefined members", () => {
  expect(canonicalJson({ b: 1, a: { d: [3, { z: 1, y: undefined, x: null }], c: "s" } })).toBe('{"a":{"c":"s","d":[3,{"x":null,"z":1}]},"b":1}');
  expect(canonicalJson([undefined, 1])).toBe("[null,1]");
});

it("hashes only the sections, independent of key order and of the envelope", () => {
  const sections = { mcpServers: [{ serverId: "a", serverUrl: "u", defaultServerLabel: "a" }], modelDefaults: { agentRun: { providerId: "p", apiKind: "k", model: "m" } } };
  const hash = contentHash(sections);
  expect(hash).toBe(sha256(canonicalJson(sections)));
  expect(contentHash({ displayName: "A", description: "B", tags: ["x"], metadata: { icon: "i" }, modelDefaults: { agentRun: { model: "m", apiKind: "k", providerId: "p" } }, mcpServers: [{ defaultServerLabel: "a", serverUrl: "u", serverId: "a" }] })).toBe(hash);
  expect(contentHash({ ...sections, profiles: [] })).not.toBe(hash);
  // Shared vaults and workspaces are applied, so they are part of the hash.
  expect(contentHash({ ...sections, vaults: ["analyst-keys"] })).not.toBe(hash);
  expect(contentHash({ ...sections, workspaces: [{ workspaceId: "docs" }] })).not.toBe(hash);
});

it("lists entries in apply order with model default slots counting one each", () => {
  const content = {
    profiles: [{ profileId: "analyst" }],
    mcpServers: [{ serverId: "b" }, { serverId: "a" }],
    modelDefaults: { speechToText: { providerId: "o", apiKind: "t", model: "w" }, agentRun: { providerId: "o", apiKind: "r", model: "g" } },
    credentials: [{ credentialId: "token" }],
  };
  expect(templateEntries(content).map(entry => `${entry.kind}:${entry.resourceId}`)).toEqual(["credential:token", "modelDefault:agentRun", "modelDefault:speechToText", "mcpServer:b", "mcpServer:a", "profile:analyst"]);
  expect(entryCount(content)).toBe(6);
  expect(templateEntries(content)[1]!.hash).toBe(sha256(canonicalJson({ providerId: "o", apiKind: "r", model: "g" })));
});

it("reaches universes by scope, lets required beat offered and links offered templates only when chosen", () => {
  const rules: TemplateRule[] = [
    { templateId: "deployment-offered", scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: false },
    { templateId: "both", scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: false },
    { templateId: "both", scope: "personalOrganizations", organizationId: null, mode: "required", takeOver: false, starter: false },
    { templateId: "org", scope: "organization", organizationId: "a", mode: "required", takeOver: true, starter: false },
    { templateId: "org", scope: "deployment", organizationId: null, mode: "required", takeOver: false, starter: false },
  ];
  const team = { organizationId: "a", personal: false };
  const personal = { organizationId: "p", personal: true };
  const teamReach = templateReach(rules, [{ templateId: "deployment-offered", takeOver: true }, { templateId: "unknown", takeOver: false }], team);
  expect([...teamReach.keys()].sort()).toEqual(["both", "deployment-offered", "org"]);
  expect(teamReach.get("org")).toEqual({ templateId: "org", mode: "required", scope: "organization", linked: true, takeOver: true, starter: false });
  expect(teamReach.get("both")).toMatchObject({ mode: "offered", linked: false });
  expect(teamReach.get("deployment-offered")).toMatchObject({ mode: "offered", linked: true, takeOver: true });
  const personalReach = templateReach(rules, [{ templateId: "both", takeOver: true }], personal);
  expect(personalReach.get("both")).toEqual({ templateId: "both", mode: "required", scope: "personalOrganizations", linked: true, takeOver: false, starter: false });
  expect(personalReach.get("org")).toMatchObject({ scope: "deployment", takeOver: false });
  // Required by scope (organization first), then chosen ones, each by handle.
  expect(linkOrder(teamReach.values(), id => id).map(link => link.templateId)).toEqual(["org", "deployment-offered"]);
  expect(linkOrder(personalReach.values(), id => id).map(link => link.templateId)).toEqual(["both", "org"]);
});

it("decides each row of the ownership table", () => {
  const entry = server();
  // No row: an absent id is claimed and created; a taken one is skipped unless the link takes over.
  expect(decideEntry(entry, undefined, undefined, mine, false, handles)).toEqual({ action: "create", write: true, claim: true });
  expect(decideEntry(entry, undefined, { revision: 1 }, mine, false, handles)).toEqual({ action: "skip", write: false, claim: false, heldByTemplate: null });
  expect(decideEntry(entry, undefined, { revision: 1 }, mine, true, handles)).toEqual({ action: "takeOver", write: true, claim: true });
  // Another template's row: always skipped, takeover or not.
  expect(decideEntry(entry, row(entry, { templateId: other }), { revision: 1 }, mine, true, handles)).toEqual({ action: "skip", write: false, claim: false, heldByTemplate: "other" });
  // This template's row: the template wins.
  expect(decideEntry(entry, row(entry), { revision: 3 }, mine, false, handles)).toMatchObject({ action: "unchanged", write: false });
  expect(decideEntry(entry, row(entry, { entryHash: "older" }), { revision: 3 }, mine, false, handles)).toMatchObject({ action: "update", write: true, localEdit: false });
  expect(decideEntry(entry, row(entry), { revision: 4, value: { serverId: "warehouse", serverUrl: "https://edited.example.com" } }, mine, false, handles)).toMatchObject({ action: "update", write: true, localEdit: true });
  expect(decideEntry(entry, row(entry), undefined, mine, false, handles)).toEqual({ action: "create", write: true, claim: false });
  // A claim whose write was never confirmed is completed.
  expect(decideEntry(entry, row(entry, { entryHash: null, revision: null }), { revision: 1 }, mine, false, handles)).toMatchObject({ action: "update", write: true });
});

it("writes a credential each time and compares a model default by value", () => {
  const [credential, model] = templateEntries({ credentials: [{ credentialId: "token" }], modelDefaults: { agentRun: { providerId: "o", apiKind: "r", model: "g" } } });
  expect(decideEntry(credential!, row(credential!, { revision: null }), { revision: null }, mine, false, handles)).toEqual({ action: "unchanged", write: true, claim: false });
  expect(decideEntry(credential!, row(credential!, { entryHash: "older", revision: null }), { revision: null }, mine, false, handles)).toEqual({ action: "update", write: true, claim: false });
  expect(decideEntry(model!, row(model!, { revision: null }), { revision: null, value: { model: "g", apiKind: "r", providerId: "o" } }, mine, false, handles)).toMatchObject({ action: "unchanged", write: false });
  expect(decideEntry(model!, row(model!, { revision: null }), { revision: null, value: { providerId: "o", apiKind: "r", model: "other" } }, mine, false, handles)).toMatchObject({ action: "update", write: true, localEdit: true });
  // A slot the universe set itself is a collision.
  expect(decideEntry(model!, undefined, { revision: null, value: { providerId: "o", apiKind: "r", model: "other" } }, mine, false, handles)).toMatchObject({ action: "skip", heldByTemplate: null });
});

it("reports a credential whose settings were changed in the universe as a local edit", () => {
  const [credential] = templateEntries({ credentials: [{ credentialId: "token", displayName: "Warehouse", scopes: ["read"] }] });
  const live = { credentialId: "token", displayName: "Warehouse", scopes: ["read"], metadata: {}, audience: null, exposure: "brokered", providerId: "static", hasSecret: true, revision: 7 };
  // The settings the template last wrote: unchanged, and written again.
  expect(decideEntry(credential!, row(credential!, { revision: null }), { revision: null, value: live }, mine, false, handles)).toEqual({ action: "unchanged", write: true, claim: false });
  // A setting changed, added or removed in the universe is replaced.
  for (const edited of [{ ...live, displayName: "Renamed" }, { ...live, subjectHint: "ops@example.com" }, { ...live, scopes: [] }, { ...live, metadata: { team: "a" } }]) {
    expect(decideEntry(credential!, row(credential!, { revision: null }), { revision: null, value: edited }, mine, false, handles)).toEqual({ action: "update", write: true, claim: false, localEdit: true });
  }
  // A changed template is an update, not a local edit, and fixed fields never count.
  expect(decideEntry(credential!, row(credential!, { entryHash: "older", revision: null }), { revision: null, value: { ...live, displayName: "Renamed" } }, mine, false, handles)).toEqual({ action: "update", write: true, claim: false });
  expect(credentialMatches(credential!.body, { ...live, exposure: "retrievable", providerId: "other", hasSecret: false })).toBe(true);
  // The expiry belongs to the value a member set, so setting one is no local edit.
  expect(credentialMatches(credential!.body, { ...live, expiresAtMs: 1_900_000_000_000 })).toBe(true);
  expect(decideEntry(credential!, row(credential!, { revision: null }), { revision: null, value: { ...live, expiresAtMs: 1_900_000_000_000 } }, mine, false, handles)).toEqual({ action: "unchanged", write: true, claim: false });
});

it("does not count a sign-in as a local edit of an MCP server", () => {
  const entry = server({ authPolicy: { type: "requiredOAuth", resource: "https://mcp.example.com" } });
  const signedIn = { ...entry.body, credential: { type: "credential", credentialId: "oauth", vault: "u" }, status: "active", revision: 4 };
  expect(decideEntry(entry, row(entry), { revision: 4, value: signedIn }, mine, false, handles)).toMatchObject({ action: "update", localEdit: false });
});

it("carries an OAuth sign-in's credential and status over a server entry that names none", () => {
  const oauth = { serverId: "docs", serverUrl: "https://docs/mcp", authPolicy: { type: "requiredOAuth", resource: "https://docs" } };
  const live = { ...oauth, credential: { type: "credential", credentialId: "signed-in", vault: "universe" }, status: "active" };
  expect(withCarriedSignIn(oauth, live)).toEqual({ ...oauth, credential: live.credential, status: "active" });
  expect(withCarriedSignIn({ ...oauth, status: "disabled" }, live)).toMatchObject({ credential: live.credential, status: "disabled" });
  expect(withCarriedSignIn({ ...oauth, credential: { type: "credential", credentialId: "own" } }, live)).toMatchObject({ credential: { credentialId: "own" } });
  expect(withCarriedSignIn({ serverId: "plain", authPolicy: { type: "requiredBearer" } }, live)).toEqual({ serverId: "plain", authPolicy: { type: "requiredBearer" } });
  // An entry that waits for the sign-in leaves the server as the sign-in made it.
  expect(withCarriedSignIn({ ...oauth, status: "needsAuthConfig" }, live)).toEqual({ ...oauth, credential: live.credential, status: "active" });
});

it("writes a required sign-in that has not happened yet as waiting for it", () => {
  // The runtime refuses an active server without a credential, so the first
  // apply of a sign-in-per-universe entry must not ask for one.
  const oauth = { serverId: "docs", serverUrl: "https://docs/mcp", authPolicy: { type: "requiredOAuth", resource: "https://docs" } };
  const waiting = { ...oauth, status: "needsAuthConfig" };
  expect(withCarriedSignIn(oauth, undefined)).toEqual(waiting);
  expect(withCarriedSignIn(oauth, { ...waiting, revision: 1 })).toEqual(waiting);
  expect(withCarriedSignIn({ ...oauth, status: "active" }, undefined)).toEqual(waiting);
  expect(withCarriedSignIn({ ...oauth, status: "disabled" }, undefined)).toEqual({ ...oauth, status: "disabled" });
  // An optional sign-in is usable without one.
  const optional = { ...oauth, authPolicy: { type: "optionalOAuth", resource: "https://docs" } };
  expect(withCarriedSignIn(optional, undefined)).toBe(optional);
  // Signed in since the last apply: written again with the sign-in, not a local edit.
  const entry = server(oauth);
  const signedIn = { ...entry.body, credential: { type: "credential", credentialId: "oauth", vault: "u" }, status: "active", revision: 2 };
  expect(decideEntry(entry, row(entry, { revision: 1 }), { revision: 2, value: signedIn }, mine, false, handles)).toMatchObject({ action: "update", localEdit: false });
});

it("carries a sign-in's status only where the entry names none, and never a disable", () => {
  const oauth = { serverId: "docs", serverUrl: "https://docs/mcp", authPolicy: { type: "requiredOAuth", resource: "https://docs" } };
  const credential = { type: "credential", credentialId: "signed-in", vault: "universe" };
  const disabled = { ...oauth, credential, status: "disabled" };
  // The template enables a server it once disabled, or no longer says.
  expect(withCarriedSignIn({ ...oauth, status: "active" }, disabled)).toEqual({ ...oauth, status: "active", credential });
  expect(withCarriedSignIn(oauth, disabled)).toEqual({ ...oauth, credential });
  // An Owner's disable of a template's server is a local edit, replaced and reported.
  const entry = server(oauth);
  expect(decideEntry(entry, row(entry), { revision: 4, value: { ...entry.body, credential, status: "disabled", revision: 4 } }, mine, false, handles)).toMatchObject({ action: "update", localEdit: true });
  expect(decideEntry(entry, row(entry), { revision: 4, value: { ...entry.body, credential, status: "active", revision: 4 } }, mine, false, handles)).toMatchObject({ action: "update", localEdit: false });
});

it("never carries a sign-in to another server URL or OAuth resource", () => {
  const oauth = { serverId: "docs", serverUrl: "https://docs/mcp", authPolicy: { type: "requiredOAuth", resource: "https://docs" } };
  const live = { ...oauth, credential: { type: "credential", credentialId: "signed-in", vault: "universe" }, status: "active" };
  const moved = { ...oauth, serverUrl: "https://elsewhere/mcp" };
  expect(withCarriedSignIn(moved, live)).toEqual({ ...moved, status: "needsAuthConfig" });
  const otherResource = { ...oauth, authPolicy: { type: "requiredOAuth", resource: "https://elsewhere" } };
  expect(withCarriedSignIn(otherResource, live)).toEqual({ ...otherResource, status: "needsAuthConfig" });
  // Optional or required, a sign-in for the same server and resource is kept.
  expect(withCarriedSignIn({ ...oauth, authPolicy: { type: "optionalOAuth", resource: "https://docs" } }, live)).toMatchObject({ credential: live.credential });
});

it("drops this template's rows whose ids it no longer declares, and removes them in the reverse of the apply order", () => {
  const entries = templateEntries({ mcpServers: [{ serverId: "kept" }], workspaces: [{ workspaceId: "docs", files: [{ path: "kept.md", content: "k" }] }] });
  const owned = (kind: OwnershipRow["kind"], resourceId: string, templateId = mine): OwnershipRow => ({ kind, resourceId, templateId, entryHash: "h", revision: 1 });
  const rows: OwnershipRow[] = [
    owned("mcpServer", "kept"), owned("mcpServer", "dropped"), owned("profile", "kept"), owned("mcpServer", "theirs", other),
    owned("workspace", "docs"), owned("workspace", "gone"), owned("credential", "token"), owned("modelDefault", "agentRun"),
  ];
  const dropped = droppedRows(rows, entries, mine);
  expect(dropped.map(row => `${row.kind}:${row.resourceId}`)).toEqual(["mcpServer:dropped", "profile:kept", "workspace:gone", "credential:token", "modelDefault:agentRun"]);
  expect(inRemovalOrder(dropped).map(row => row.kind)).toEqual(["profile", "workspace", "mcpServer", "modelDefault", "credential"]);
});

it("reports a link incomplete when an entry was skipped or failed, and backs off", () => {
  expect(linkStatus([{ outcome: "created" }, { outcome: "unchanged" }, { outcome: "removed" }])).toBe("applied");
  expect(linkStatus([{ outcome: "created" }, { outcome: "skipped" }])).toBe("incomplete");
  expect(linkStatus([{ outcome: "failed" }])).toBe("incomplete");
  expect([1, 2, 3, 8, 20].map(retryDelayMs)).toEqual([30_000, 60_000, 120_000, 3_600_000, 3_600_000]);
});

it("names the shared vaults an MCP server refers to that the universe lacks", () => {
  const entries = templateEntries({ mcpServers: [
    { serverId: "a", credential: { type: "credential", credentialId: "k", vault: "analyst-keys" }, headers: { "x-api-key": { type: "credential", credentialId: "w", vault: "warehouse" }, "x-route": { type: "literal", value: "v" } } },
    { serverId: "b", credential: { type: "credential", credentialId: "own" }, headers: { "x-key": { type: "credential", credentialId: "k", vault: "UNIVERSE-ID" } } },
  ] });
  expect(missingVaults(entries, "universe-id", [{ vaultId: "vault-1", handle: "warehouse" }])).toEqual(["analyst-keys"]);
  expect(missingVaults(entries, "universe-id", [{ vaultId: "vault-1", handle: "warehouse" }, { vaultId: "vault-2", handle: "analyst-keys" }])).toEqual([]);
  // A vault the template attaches is not missing.
  expect(missingVaults(entries, "universe-id", [{ vaultId: "vault-1", handle: "warehouse" }], ["analyst-keys"])).toEqual([]);
});

it("lets the winning rule decide whether a template is installed or copied, and never lets a copy take over", () => {
  const rules: TemplateRule[] = [
    { templateId: "skills", scope: "organization", organizationId: "a", mode: "required", takeOver: false, starter: false },
    { templateId: "skills", scope: "personalOrganizations", organizationId: null, mode: "required", takeOver: false, starter: true },
    { templateId: "prompts", scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: true },
  ];
  expect(templateReach(rules, [], { organizationId: "a", personal: false }).get("skills")).toMatchObject({ mode: "required", starter: false });
  expect(templateReach(rules, [], { organizationId: "p", personal: true }).get("skills")).toMatchObject({ mode: "required", starter: true });
  // An Owner's takeover is ignored for a copy.
  expect(templateReach(rules, [{ templateId: "prompts", takeOver: true }], { organizationId: "a", personal: false }).get("prompts")).toEqual({ templateId: "prompts", mode: "offered", scope: "deployment", linked: true, takeOver: false, starter: true });
});

/// A manifest holding the given files, each with its text as content.
function manifest(files: Record<string, string>): TemplateManifest {
  const root: TemplateManifest["root"] = { entries: {} };
  let bytes = 0;
  for (const [path, text] of Object.entries(files)) {
    const segments = path.split("/");
    const name = segments.pop()!;
    let entries = root.entries;
    for (const segment of segments) {
      const next = entries[segment] ??= { kind: "directory", entries: {} };
      if (next.kind !== "directory") throw new Error("a file blocks a folder");
      entries = next.entries;
    }
    const content = new TextEncoder().encode(text);
    entries[name] = { kind: "file", blob_ref: templateBlobRef(content), size_bytes: content.length, executable: false };
    bytes += content.length;
  }
  return { root, totals: { files: Object.keys(files).length, bytes } };
}

it("lists each workspace as one entry after MCP servers, its hash saying whether it is managed or open", () => {
  const skills = { workspaceId: "skills", displayName: "Skills", contents: "managed" as const, files: [{ path: ".agents/skills/review", directory: [{ path: "SKILL.md", content: "Review." }] }, { path: "README.md", content: "Hi" }] };
  const content = { profiles: [{ profileId: "analyst" }], workspaces: [skills, { workspaceId: "empty" }], mcpServers: [{ serverId: "a" }] };
  const entries = templateEntries(content);
  expect(entries.map(entry => `${entry.kind}:${entry.resourceId}`)).toEqual(["mcpServer:a", "workspace:skills", "workspace:empty", "profile:analyst"]);
  expect(entries[1]!.hash).toBe(`managed:${sha256(canonicalJson(skills))}`);
  expect(entries[2]!.hash).toBe(`open:${sha256(canonicalJson({ workspaceId: "empty" }))}`);
  expect(entryCount(content)).toBe(4);
  expect([entries[1]!, entries[2]!].map(entry => rowContents({ entryHash: entry.hash }))).toEqual(["managed", "open"]);
  expect(rowContents({ entryHash: null })).toBeUndefined();
  expect(declaredContents(content, "skills")).toBe("managed");
  expect(declaredContents(content, "empty")).toBe("open");
  expect(declaredContents(content, "absent")).toBeUndefined();
});

it("decides a workspace by ownership like any id, then a managed one by its head and an open one by its name only", () => {
  const files = [{ path: "guides/style.md", content: "Plain." }];
  const [managed, open] = templateEntries({ workspaces: [{ workspaceId: "docs", contents: "managed", files }, { workspaceId: "notes", displayName: "Notes", files }] });
  const live = (revision: number, displayName: string | null = null) => ({ revision, value: { displayName, headSnapshotRef: "head" } });
  // No row: a missing one is claimed and created; an existing one is skipped unless the link takes over.
  expect(decideEntry(managed!, undefined, undefined, mine, false, handles)).toEqual({ action: "create", write: true, claim: true });
  expect(decideEntry(managed!, undefined, live(3), mine, false, handles)).toEqual({ action: "skip", write: false, claim: false, heldByTemplate: null });
  expect(decideEntry(open!, undefined, live(3), mine, true, handles)).toEqual({ action: "takeOver", write: true, claim: true });
  expect(decideEntry(open!, row(open!, { templateId: other }), live(3), mine, true, handles)).toMatchObject({ action: "skip", heldByTemplate: "other" });
  // Managed: compared by blob ref, size and executable bit.
  expect(decideEntry(managed!, row(managed!), live(3), mine, false, handles, manifest({ "guides/style.md": "Plain." }))).toEqual({ action: "unchanged", write: false, claim: false });
  expect(decideEntry(managed!, row(managed!), live(4), mine, false, handles, manifest({ "guides/style.md": "Plain.", "notes.md": "x" }))).toEqual({ action: "update", write: true, claim: false, localEdit: true });
  expect(decideEntry(managed!, row(managed!, { entryHash: "managed:older" }), live(3), mine, false, handles, manifest({ "guides/style.md": "Older." }))).toEqual({ action: "update", write: true, claim: false });
  // Switched from open: the head holds what was written into it, which is replaced.
  expect(decideEntry(managed!, row(managed!, { entryHash: "open:older" }), live(9), mine, false, handles, manifest({ "mine.md": "x" }))).toEqual({ action: "update", write: true, claim: false, replacesContents: true });
  expect(decideEntry(managed!, row(managed!), undefined, mine, false, handles)).toEqual({ action: "create", write: true, claim: false });
  // Open: never written for its files, whatever they are; renamed when the name differs.
  expect(decideEntry(open!, row(open!), live(9, "Notes"), mine, false, handles)).toEqual({ action: "unchanged", write: false, claim: false });
  expect(decideEntry(open!, row(open!, { entryHash: "open:older" }), live(9, "Notes"), mine, false, handles)).toEqual({ action: "unchanged", write: false, claim: false });
  expect(decideEntry(open!, row(open!), live(9, "Old"), mine, false, handles)).toEqual({ action: "update", write: true, claim: false });
});

it("removes a workspace that was managed when last written and releases an open one", () => {
  const workspace = (entryHash: string | null) => ({ kind: "workspace" as const, resourceId: "docs", entryHash });
  expect(removalOf(workspace("managed:h"), {})).toBe("remove");
  expect(removalOf(workspace("open:h"), {})).toBe("release");
  // A claim never written, and a managed one its owner now declares open, are released.
  expect(removalOf(workspace(null), {})).toBe("release");
  expect(removalOf(workspace("managed:h"), { workspaces: [{ workspaceId: "docs" }] })).toBe("release");
  expect(removalOf(workspace("managed:h"), { workspaces: [{ workspaceId: "docs", contents: "managed" }] })).toBe("remove");
  expect(removalOf({ kind: "profile", resourceId: "analyst", entryHash: null }, {})).toBe("remove");
});

it("finds the workspaces a profile's configuration attaches with edit", () => {
  expect(editAttachments({ features: { vfs: { workspaces: [{ workspaceId: "a", access: "edit", path: "/a" }, { workspaceId: "b", access: "read", path: "/b" }, { access: "edit", path: "/c" }] } } })).toEqual(["a"]);
  expect(editAttachments(undefined)).toEqual([]);
  expect(editAttachments({ features: { vfs: null } })).toEqual([]);
});

it("copies only what is free, leaving taken ids and what another template manages alone", () => {
  const entries = templateEntries({ mcpServers: [{ serverId: "warehouse" }], workspaces: [{ workspaceId: "docs", contents: "managed", files: [{ path: "a.md", content: "A" }] }] });
  const [server, docs] = [entries[0]!, entries[1]!];
  const live = (servers: string[], workspaces: string[]): LiveState => ({
    credential: new Map(), modelDefault: new Map(), profile: new Map(), mcpServer: new Map(servers.map(id => [id, { revision: 1 }])),
    workspace: new Map(workspaces.map(id => [id, { revision: 1 }])), heads: new Map(),
  });
  expect(decideCopy(server, [], live([], []), handles)).toEqual({ action: "create" });
  expect(decideCopy(server, [], live(["warehouse"], []), handles)).toEqual({ action: "present" });
  expect(decideCopy(server, [row(server, { templateId: other })], live([], []), handles)).toEqual({ action: "present", heldByTemplate: "other" });
  expect(decideCopy(docs, [], live([], []), handles)).toEqual({ action: "create" });
  expect(decideCopy(docs, [], live([], ["docs"]), handles)).toEqual({ action: "present" });
  expect(decideCopy(docs, [row(docs, { templateId: other })], live([], []), handles)).toEqual({ action: "present", heldByTemplate: "other" });
});

it("names the local resources that use something a change removes", () => {
  const removed = [{ kind: "credential" as const, resourceId: "token" }, { kind: "mcpServer" as const, resourceId: "warehouse" }, { kind: "profile" as const, resourceId: "analyst" }, { kind: "workspace" as const, resourceId: "skills" }];
  const servers = [
    { serverId: "local", headers: { "x-key": { type: "credential", credentialId: "token" } } },
    { serverId: "shared", credential: { type: "credential", credentialId: "token", vault: "analyst-keys" } },
    { serverId: "own-vault", credential: { type: "credential", credentialId: "token", vault: "UNIVERSE" } },
    { serverId: "warehouse", credential: { type: "credential", credentialId: "token" } },
    { serverId: "managed", credential: { type: "credential", credentialId: "token" } },
  ];
  const profiles = [
    { profileId: "local", config: { features: { mcp: { servers: [{ serverId: "warehouse" }, { serverId: "other" }] }, subagents: { agents: [{ profileId: "analyst" }] }, vfs: { workspaces: [{ workspaceId: "skills", access: "read", path: "/skills" }, { workspaceId: "notes", access: "edit", path: "/notes" }] } } } },
    { profileId: "analyst", config: { features: { mcp: { servers: [{ serverId: "warehouse" }] } } } },
    { profileId: "plain" },
  ];
  expect(planDependents(removed, [...removed, { kind: "mcpServer", resourceId: "managed" }], "universe", servers, profiles)).toEqual([
    { kind: "mcpServer", resourceId: "local", dependsOn: { kind: "credential", resourceId: "token" } },
    { kind: "mcpServer", resourceId: "own-vault", dependsOn: { kind: "credential", resourceId: "token" } },
    { kind: "profile", resourceId: "local", dependsOn: { kind: "mcpServer", resourceId: "warehouse" } },
    { kind: "profile", resourceId: "local", dependsOn: { kind: "workspace", resourceId: "skills" } },
    { kind: "profile", resourceId: "local", dependsOn: { kind: "profile", resourceId: "analyst" } },
  ]);
});

it("applies a universe's document before every template, and stages its credentials apart", () => {
  const reach = templateReach([{ templateId: "aaa", scope: "organization", organizationId: "org", mode: "required", takeOver: false, starter: false }], [], { organizationId: "org", personal: false });
  reach.set("zzz", documentReach("zzz", false));
  expect(linkOrder(reach.values(), id => id).map(link => link.templateId)).toEqual(["zzz", "aaa"]);
  expect(documentReach("zzz", true)).toMatchObject({ mode: "required", linked: true, takeOver: false, starter: true });
  const entries = templateEntries({ credentials: [{ credentialId: "token" }], profiles: [{ profileId: "analyst" }] });
  expect(stageEntries(entries, "credentials").map(entry => entry.kind)).toEqual(["credential"]);
  expect(stageEntries(entries, "rest").map(entry => entry.kind)).toEqual(["profile"]);
  expect(stageEntries(entries, undefined)).toHaveLength(2);
});

it("counts a document's empty section as present and a left-out one as released", () => {
  expect([...absentKinds({ modelDefaults: {}, mcpServers: [] })].sort()).toEqual(["credential", "profile", "workspace"]);
  expect(absentKinds({ credentials: [], modelDefaults: {}, mcpServers: [], profiles: [], workspaces: [] }).size).toBe(0);
});
