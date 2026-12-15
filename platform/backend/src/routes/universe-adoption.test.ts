import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { organizationFixture } from "../../test/organization-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
let inventory: Map<string, Record<string, unknown>>;
let failConfiguration = false;
let requests: Array<ReturnType<typeof decodeHttpRequest>>;
/// Each runtime universe's shared vaults, and a refusal of any change to them.
let sharedVaults: Map<string, string[]>;
let listRefusal: string | undefined;
/// Shared vaults something in a universe uses: removing one is refused.
let usedVaults: Set<string>;
/// The runtime's shared vaults, by handle.
let listedVaults: Record<string, string>;
const newId = "22222222-2222-4222-8222-222222222222";
const vaultIds = { deployment: "aaaaaaaa-0000-4000-8000-000000000001", organization: "aaaaaaaa-0000-4000-8000-000000000002", other: "aaaaaaaa-0000-4000-8000-000000000003", offered: "aaaaaaaa-0000-4000-8000-000000000004" };
beforeEach(async () => {
  fixture = await organizationFixture(); failConfiguration = false; requests = []; sharedVaults = new Map(); listRefusal = undefined; usedVaults = new Set(); listedVaults = { ...vaultIds };
  inventory = new Map([[fixture.universe.lightspeedUniverseId, runtimeView(fixture.universe.lightspeedUniverseId, "work")]]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init); requests.push(request);
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: "1", caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    if (request.operation === "deployment/environment-providers/bindings/replace") {
      return Response.json({ bindings: request.params.providerIds.map((providerId: string) => ({ providerId })) });
    }
    if (request.operation === "deployment/vaults/list") return Response.json({ vaults: Object.entries(listedVaults).map(([handle, vaultId]) => ({ vaultId, handle, universes: 0, createdAtMs: 1, updatedAtMs: 1 })) });
    if (request.operation === "vaults/list") {
      return Response.json({ vaults: [{ vaultId: request.universe, own: true, position: 0 }, ...(sharedVaults.get(request.universe!) ?? []).map((vaultId, index) => ({ vaultId, own: false, position: index + 1 }))] });
    }
    if (request.operation === "deployment/universes/vaults/put") {
      if (listRefusal) return problemResponse({ status: 409, kind: "conflict", detail: listRefusal });
      const removed = (sharedVaults.get(request.params.universe) ?? []).find(vaultId => usedVaults.has(vaultId) && !request.params.vaults.includes(vaultId));
      if (removed) return problemResponse({ status: 409, kind: "conflict", detail: `credential vault ${removed} is still used` });
      sharedVaults.set(request.params.universe, request.params.vaults); return Response.json({ vaults: [] });
    }
    const id = String(request.params.universeId ?? request.params.universe);
    if (request.operation === "deployment/universes/create") {
      const prior = inventory.get(id);
      const universe = prior ?? { ...runtimeView(id, String(request.params.handle)), metadata: request.params.metadata ?? {}, protected: request.params.protected ?? false, expiresAtMs: request.params.expiresAtMs ?? null };
      if (!prior) sharedVaults.set(id, request.params.vaults ?? []);
      inventory.set(id, universe); return Response.json({ created: !prior, universe });
    }
    if (request.operation === "deployment/universes/list") return Response.json({ universes: [...inventory.values()] });
    const current = inventory.get(id);
    if (!current) return problemResponse({ type: "about:blank", title: "Not found", detail: "universe not found", status: 404, kind: "notFound" });
    if (request.operation === "deployment/universes/configuration/put") {
      if (failConfiguration) throw new Error("interrupted");
      const { universe: _, ...changes } = request.params; Object.assign(current, changes);
    }
    if (request.operation === "deployment/universes/expiry/put") current.expiresAtMs = request.params.expiresAtMs;
    return Response.json({ universe: current });
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });
function runtimeView(id: string, handle: string) { return { universeId: id, handle, metadata: {}, protected: false, expiresAtMs: null, createdAtMs: 1, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0 }; }

it("creates into an explicit organization, reserves its quota and grants the current Creator initial ownership", async () => {
  await fixture.asUser("creator");
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "New" });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ universe: { organizationId: "organization-a", role: "owner", createdBy: "creator", lightspeedUniverseId: newId } });
  const [created] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId));
  expect(await fixture.db.select().from(schema.universeGrants).where(eq(schema.universeGrants.universeId, created!.id))).toMatchObject([{ userId: "creator", role: "owner" }]);
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { name: "Over quota" })).status).toBe(409);
});
/** Rules giving organization A's universes a required vault of the
 * deployment and one of their own, and offering another; organization B's
 * required vault does not reach them. */
async function seedRules() {
  await fixture.db.insert(schema.environmentProviderRules).values([
    { providerId: "required", scope: "organization", organizationId: "organization-a", mode: "required" },
    { providerId: "optional", scope: "deployment", mode: "offered" },
  ]);
  await fixture.db.insert(schema.vaultRules).values([
    { vaultId: vaultIds.deployment, scope: "deployment", mode: "required" },
    { vaultId: vaultIds.organization, scope: "organization", organizationId: "organization-a", mode: "required" },
    { vaultId: vaultIds.other, scope: "organization", organizationId: "organization-b", mode: "required" },
    { vaultId: vaultIds.offered, scope: "deployment", mode: "offered" },
  ]);
}
it("creates a universe with the shared vaults its rules require, most specific first", async () => {
  await seedRules();
  await fixture.asUser("creator");
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "New" })).status).toBe(200);
  expect(requests.find(request => request.operation === "deployment/universes/create")?.params.vaults).toEqual([vaultIds.organization, vaultIds.deployment]);
  expect(requests.some(request => request.operation === "deployment/universes/vaults/put")).toBe(false);
  expect(requests.find(request => request.operation === "deployment/environment-providers/bindings/replace")?.params)
    .toEqual({ universe: newId, providerIds: ["required"] });
});
it("writes the list of a universe the runtime already created when its creation is retried", async () => {
  await fixture.asUser("creator"); failConfiguration = true;
  await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Retried" });
  expect(sharedVaults.get(newId)).toEqual([]);
  await seedRules(); failConfiguration = false; requests = [];
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Retried" })).status).toBe(200);
  expect(requests.find(request => request.operation === "deployment/universes/create")?.params.vaults).toEqual([vaultIds.organization, vaultIds.deployment]);
  expect(sharedVaults.get(newId)).toEqual([vaultIds.organization, vaultIds.deployment]);
});
it("refuses a creation whose rules would give the universe more than seven shared vaults, and releases its reservation", async () => {
  await fixture.db.insert(schema.vaultRules).values(Array.from({ length: 8 }, (_, index) => ({ vaultId: `bbbbbbbb-0000-4000-8000-00000000000${index}`, scope: "deployment" as const, mode: "required" as const })));
  for (let index = 0; index < 8; index++) listedVaults[`v${index}`] = `bbbbbbbb-0000-4000-8000-00000000000${index}`;
  await fixture.asUser("creator");
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Crowded" });
  expect(response.status).toBe(409);
  expect(await response.text()).toContain("more than 7 shared vaults");
  expect(requests.some(request => request.operation === "deployment/universes/create")).toBe(false);
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId))).toHaveLength(0);
});
it("keeps the reservation of a universe the runtime already created when its retry has too many shared vaults", async () => {
  await fixture.asUser("creator"); failConfiguration = true;
  await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Crowded later" });
  await fixture.db.insert(schema.vaultRules).values(Array.from({ length: 8 }, (_, index) => ({ vaultId: `bbbbbbbb-0000-4000-8000-00000000000${index}`, scope: "deployment" as const, mode: "required" as const })));
  for (let index = 0; index < 8; index++) listedVaults[`v${index}`] = `bbbbbbbb-0000-4000-8000-00000000000${index}`;
  failConfiguration = false;
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Crowded later" });
  expect(response.status).toBe(409);
  expect(await response.text()).toContain("more than 7 shared vaults");
  expect((await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId)))[0]?.status).toBe("provisioning");
});
it("repairs a universe with its computed shared vaults, and rewrites those of one the runtime still has", async () => {
  await seedRules();
  await fixture.asUser("owner", true);
  inventory.delete(fixture.universe.lightspeedUniverseId);
  expect((await fixture.request(`/api/ui/universes/${fixture.universe.id}/engine`, "POST")).status).toBe(200);
  expect(requests.find(request => request.operation === "deployment/universes/create")?.params.vaults).toEqual([vaultIds.organization, vaultIds.deployment]);

  sharedVaults.set(fixture.universe.lightspeedUniverseId, [vaultIds.other]);
  requests = [];
  expect(await (await fixture.request(`/api/ui/universes/${fixture.universe.id}/engine`, "POST")).json()).toEqual({ created: false });
  expect(sharedVaults.get(fixture.universe.lightspeedUniverseId)).toEqual([vaultIds.organization, vaultIds.deployment]);
  expect(requests.find(request => request.operation === "deployment/environment-providers/bindings/replace")?.params)
    .toEqual({ universe: fixture.universe.lightspeedUniverseId, providerIds: ["required"] });
});
it("gives an adopted universe the shared vaults its rules give it", async () => {
  await seedRules();
  inventory.set(newId, runtimeView(newId, "orphan"));
  sharedVaults.set(newId, [vaultIds.other]);
  await fixture.asUser("owner", true);
  const response = await fixture.request("/organizations/organization-a/universes/adopt", "POST", { lightspeedUniverseId: newId, name: "Adopted", initialOwner: { kind: "user", id: "creator" } });
  expect(response.status).toBe(200);
  expect(sharedVaults.get(newId)).toEqual([vaultIds.organization, vaultIds.deployment]);
  expect(requests.find(request => request.operation === "deployment/environment-providers/bindings/replace")?.params)
    .toEqual({ universe: newId, providerIds: ["required"] });
});
it("keeps an offered vault an adopted universe uses, recorded as chosen", async () => {
  await seedRules();
  inventory.set(newId, runtimeView(newId, "orphan"));
  sharedVaults.set(newId, [vaultIds.deployment, vaultIds.offered]);
  usedVaults.add(vaultIds.offered);
  await fixture.asUser("owner", true);
  const response = await fixture.request("/organizations/organization-a/universes/adopt", "POST", { lightspeedUniverseId: newId, name: "Adopted", initialOwner: { kind: "user", id: "creator" } });
  expect(response.status).toBe(200);
  expect(sharedVaults.get(newId)).toEqual([vaultIds.offered, vaultIds.organization, vaultIds.deployment]);
  const [adopted] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId));
  expect(await fixture.db.select({ vaultId: schema.universeVaultChoices.vaultId, position: schema.universeVaultChoices.position }).from(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, adopted!.id))).toEqual([{ vaultId: vaultIds.offered, position: 0 }]);
});
it("refuses an adoption that would detach a shared vault the universe still uses", async () => {
  inventory.set(newId, runtimeView(newId, "orphan"));
  sharedVaults.set(newId, [vaultIds.other]);
  listRefusal = `credential vault ${vaultIds.other} is still used by MCP server tracker; change those first`;
  await fixture.asUser("owner", true);
  const response = await fixture.request("/organizations/organization-a/universes/adopt", "POST", { lightspeedUniverseId: newId, name: "Adopted", initialOwner: { kind: "user", id: "creator" } });
  expect(response.status).toBe(409);
  const detail = (await response.json() as { detail: string }).detail;
  expect(detail).toContain("Offer or require the vault for this universe first");
  expect(detail).toContain("MCP server tracker");
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId))).toHaveLength(0);
  expect(sharedVaults.get(newId)).toEqual([vaultIds.other]);
});
it("does not let an Owner who is only an organization Member create another universe", async () => {
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "No" })).status).toBe(403);
  expect(requests).toHaveLength(0);
});
it("reserves existing Platform IDs during creation and adoption", async () => {
  const id = fixture.universe.id;
  await fixture.asUser("creator");
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: id, name: "New" })).status).toBe(409);
  expect(requests).toHaveLength(0);

  await fixture.asUser("owner", true);
  inventory.set(id, runtimeView(id, "orphan"));
  expect((await fixture.request("/organizations/organization-a/universes/adopt", "POST", {
    lightspeedUniverseId: id, name: "Orphan", initialOwner: { kind: "user", id: "creator" },
  })).status).toBe(409);
});
it("resolves handles and checks the selected row when stored UUIDs overlap", async () => {
  await fixture.db.insert(schema.member).values({
    id: "other-admin", organizationId: "organization-b", userId: "viewer", role: "admin", createdAt: new Date(),
  });
  await fixture.db.insert(schema.universes).values({
    organizationId: "organization-b", lightspeedUniverseId: fixture.universe.id, name: "Other", handle: "other",
  });
  expect((await fixture.request(`/universes/${fixture.universe.id}`)).status).toBe(404);
  const path = "/api/v1/universes/work/configuration";
  await fixture.asUser("viewer");
  expect((await fixture.request(path, "PUT", { displayName: "New name" })).status).toBe(403);
  expect(requests.some(request => request.operation === "deployment/universes/configuration/put")).toBe(false);

  await fixture.asUser("owner");
  expect((await fixture.request(path, "PUT", { displayName: "New name" })).status).toBe(200);
  expect(requests.find(request => request.operation === "deployment/universes/configuration/put")?.params.universe).toBe(fixture.universe.lightspeedUniverseId);
});
it("uses atomic runtime lifecycle settings and keeps a durable reservation on interruption", async () => {
  await fixture.asUser("creator");
  await fixture.db.update(schema.organization).set({ defaultProtected: true }).where(eq(schema.organization.id, "organization-a"));
  failConfiguration = true;
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Protected", metadata: { team: "research" } })).status).toBe(500);
  expect(inventory.get(newId)?.protected).toBe(true);
  expect(inventory.get(newId)?.metadata).toEqual({ team: "research" });
  expect((await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId)))[0]?.status).toBe("provisioning");
  failConfiguration = false;
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Protected" })).status).toBe(200);
  expect(await fixture.db.select().from(schema.universes)).toHaveLength(2);
  expect(inventory.get(newId)?.metadata).toEqual({ team: "research" });
});
it("revalidates mandatory protection when retrying a reserved creation", async () => {
  await fixture.asUser("creator"); failConfiguration = true;
  await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Pending" });
  await fixture.db.update(schema.organization).set({ requireProtected: true }).where(eq(schema.organization.id, "organization-a"));
  failConfiguration = false;
  expect((await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Pending" })).status).toBe(200);
  expect(inventory.get(newId)?.protected).toBe(true);
});
it("requires an explicit organization-member Owner for administrative adoption", async () => {
  inventory.set(newId, runtimeView(newId, "orphan"));
  await fixture.asUser("owner", true);
  expect((await fixture.request("/organizations/organization-a/universes/adopt", "POST", { lightspeedUniverseId: newId, name: "Adopted" })).status).toBe(400);
  const response = await fixture.request("/organizations/organization-a/universes/adopt", "POST", { lightspeedUniverseId: newId, name: "Adopted", initialOwner: { kind: "user", id: "creator" } });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ universe: { organizationId: "organization-a", handle: "orphan", lightspeedUniverseId: newId } });
});
it("prevents Owners from clearing protection through both native and runtime-shaped configuration", async () => {
  expect((await fixture.request(`/universes/${fixture.universe.lightspeedUniverseId}`, "PATCH", { protected: false })).status).toBe(403);
  expect((await fixture.request(`/api/v1/universes/${fixture.universe.lightspeedUniverseId}/configuration`, "PUT", { protected: false })).status).toBe(403);
  expect(requests.some(request => request.operation === "deployment/universes/configuration/put")).toBe(false);
});
it("requires existing universes to be protected without expiry before making organization protection mandatory", async () => {
  await fixture.asUser("organization-admin");
  expect((await fixture.request("/organizations/organization-a", "PATCH", { requireProtected: true })).status).toBe(409);
  inventory.get(fixture.universe.lightspeedUniverseId)!.protected = true;
  expect((await fixture.request("/organizations/organization-a", "PATCH", { requireProtected: true })).status).toBe(200);
  expect((await fixture.request(`/universes/${fixture.universe.lightspeedUniverseId}`, "PATCH", { protected: false })).status).toBe(403);
});

it("cancels an absent provisioning reservation even when its organization requires protection", async () => {
  await fixture.asUser("creator"); failConfiguration = true;
  await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Cancelled" });
  inventory.delete(newId);
  await fixture.db.update(schema.organization).set({ requireProtected: true }).where(eq(schema.organization.id, "organization-a"));
  const response = await fixture.request(`/api/v1/universes/${newId}`, "DELETE");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ universeId: newId, state: "deleted" });
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId))).toHaveLength(0);
  expect(await fixture.db.select().from(schema.organization).where(eq(schema.organization.id, "organization-a"))).toHaveLength(1);
  expect(requests.some(request => request.operation === "deployment/universes/delete")).toBe(false);
});
it("keeps real runtime protection intact when a provisioning reservation exists", async () => {
  await fixture.asUser("creator"); failConfiguration = true;
  await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Protected pending" });
  await fixture.db.update(schema.organization).set({ requireProtected: true }).where(eq(schema.organization.id, "organization-a"));
  const response = await fixture.request(`/api/v1/universes/${newId}`, "DELETE");
  expect(response.status).toBe(409);
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId))).toHaveLength(1);
  expect(requests.some(request => request.operation === "deployment/universes/delete")).toBe(false);
});
it("repairs a missing runtime with mandatory protection applied atomically", async () => {
  await fixture.asUser("owner", true);
  await fixture.db.update(schema.organization).set({ requireProtected: true }).where(eq(schema.organization.id, "organization-a"));
  inventory.delete(fixture.universe.lightspeedUniverseId);
  const response = await fixture.request(`/api/ui/universes/${fixture.universe.id}/engine`, "POST");
  expect(response.status).toBe(200);
  expect(requests.find(request => request.operation === "deployment/universes/create")?.params).toMatchObject({ protected: true, expiresAtMs: null });
  expect(inventory.get(fixture.universe.lightspeedUniverseId)?.protected).toBe(true);
});


it("archives and restores the Platform presentation without deleting runtime data or grants", async () => {
  const id = fixture.universe.lightspeedUniverseId;
  inventory.get(id)!.protected = true;
  const grants = await fixture.db.select().from(schema.universeGrants);
  for (const status of ["archived", "active"]) {
    const response = await fixture.request(`/universes/${id}`, "PATCH", { status });
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ universe: { status } });
    expect(inventory.get(id)?.protected).toBe(true);
    expect(await fixture.db.select().from(schema.universeGrants)).toEqual(grants);
  }
  expect(requests.some(request => request.operation === "deployment/universes/delete")).toBe(false);
  // A Creator sees the universe through the organization's base role, without administering it.
  await fixture.asUser("creator");
  expect((await fixture.request(`/universes/${id}`, "PATCH", { status: "archived" })).status).toBe(403);
});

it("holds an organization without its own limit to the deployment default", async () => {
  await fixture.db.update(schema.organization).set({ universeQuota: null }).where(eq(schema.organization.id, "organization-a"));
  await fixture.db.insert(schema.platformSettings).values({ key: "sharedUniverseQuota", value: 1 });
  await fixture.asUser("creator");
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Over the default" });
  expect(response.status).toBe(409);
  expect(await response.text()).toContain("quota reached");
});
