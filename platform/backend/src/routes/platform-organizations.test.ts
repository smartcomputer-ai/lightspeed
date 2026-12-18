import { afterEach, beforeEach, expect, it } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { organizationFixture } from "../../test/organization-fixture.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
beforeEach(async () => { fixture = await organizationFixture(); }, 30000);
afterEach(async () => { await fixture?.postgres.close(); });

type Listed = { organizations: Array<{ id: string; name: string; role: string; actions: string[]; personal: boolean; universeCount?: number; universeQuota: number; canCreateUniverse?: boolean }> };
const list = async () => (await (await fixture.request("/organizations")).json()) as Listed;

it("counts each organization's universes against its quota in one inventory read", async () => {
  await personalOrganization();
  await fixture.db.insert(schema.universes).values({ organizationId: "organization-a", name: "Pending", handle: "pending", lightspeedUniverseId: "22222222-2222-4222-8222-222222222222", createdBy: "owner", status: "provisioning", runtimeConfiguration: { protected: false } });
  await fixture.asUser("platform-admin", true);
  const organizations = new Map((await list()).organizations.map(organization => [organization.id, organization]));
  expect(organizations.get("organization-a")).toMatchObject({ personal: false, universeCount: 2, universeQuota: 2 });
  expect(organizations.get("organization-b")).toMatchObject({ personal: false, universeCount: 0 });
  expect(organizations.get("personal-other")).toMatchObject({ personal: true, universeCount: 0 });
});

it("tells a Platform Admin which organizations it belongs to itself", async () => {
  await personalOrganization();
  await fixture.db.insert(schema.universes).values({ organizationId: "organization-b", name: "Elsewhere", handle: "elsewhere", lightspeedUniverseId: "33333333-3333-4333-8333-333333333333", createdBy: "other", runtimeConfiguration: { protected: false } });
  await fixture.asUser("viewer", true);
  const direct = Object.fromEntries((await list()).organizations.map(organization => [organization.id, (organization as { direct?: boolean }).direct]));
  expect(direct).toEqual({ "organization-a": true, "organization-b": false, "personal-other": false });
  const universes = (await (await fixture.request("/api/ui/universes")).json()) as Array<{ handle: string; direct: boolean; role: string }>;
  expect(Object.fromEntries(universes.map(universe => [universe.handle, universe.direct]))).toEqual({ work: true, elsewhere: false });
  // Platform administration still holds both as Owner.
  expect(universes.every(universe => universe.role === "owner")).toBe(true);
});

it("keeps universe usage out of a plain member's view", async () => {
  await fixture.asUser("viewer");
  const [organization] = (await list()).organizations;
  expect(organization).toMatchObject({ id: "organization-a", role: "member" });
  expect(organization).not.toHaveProperty("universeCount");
  await fixture.asUser("organization-admin");
  expect(await (await fixture.request("/organizations/organization-a")).json()).toMatchObject({ organization: { universeCount: 1 } });
});

it("protects new universes by default in a created organization", async () => {
  await fixture.asUser("organization-admin", true);
  const response = await fixture.request("/organizations", "POST", { name: "Research", handle: "research" });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ organization: { personal: false, defaultProtected: true, universeCount: 0 } });
});

async function personalOrganization() {
  await fixture.db.insert(schema.organization).values({ id: "personal-other", name: "other", slug: "personal-other", personalUserId: "other", createdAt: new Date() });
  await fixture.db.insert(schema.member).values({ id: "personal-other-owner", organizationId: "personal-other", userId: "other", role: "admin", createdAt: new Date() });
}

it("requires deployment-wide personal administration even to preview an owner", async () => {
  await personalOrganization();
  const ensure = () => fixture.request("/organizations/personal", "PUT", {
    handle: "alias", personal: { userId: "other" }, dryRun: true,
  });
  await fixture.asUser("organization-admin");
  expect((await ensure()).status).toBe(403);
  const admin = await fixture.asUser("platform-admin", true);
  expect(await (await ensure()).json()).toEqual({ organizationId: "personal-other", handle: "personal-other", created: false });
  for (const restrictions of [{ organizationIds: ["personal-other"] }, { universeIds: ["work"] }, { readOnly: true }, { operations: ["platform/organizations/create"] }]) {
    fixture.setSubject({ ...admin, credential: { id: "limited", kind: "personalKey", restrictions } });
    expect((await ensure()).status).toBe(403);
  }
});

it("keeps a personal organization to its owner while allowing their service users", async () => {
  await personalOrganization();
  await fixture.asUser("other");
  expect((await fixture.request("/organizations/personal-other/members/creator", "PUT", { role: "member" })).status).toBe(409);
  expect((await fixture.request("/organizations/personal-other/members/other", "DELETE")).status).toBe(409);
  expect((await fixture.request("/organizations/personal-other", "PATCH", { name: "Renamed" })).status).toBe(409);
  expect((await fixture.request("/organizations/personal-other", "PATCH", { membershipPolicy: { members: [{ email: "creator@example.test", role: "member" }] } })).status).toBe(409);
  expect((await fixture.request("/organizations/personal-other", "PATCH", { defaultProtected: true })).status).toBe(200);
  expect((await fixture.request("/organizations/personal-other/service-users", "POST", { name: "CI" })).status).toBe(200);
  expect(await fixture.db.select().from(schema.member).where(eq(schema.member.organizationId, "personal-other"))).toHaveLength(1);
});

it("lets only a Platform Admin change an organization's universe quota", async () => {
  await fixture.asUser("organization-admin");
  expect((await fixture.request("/organizations/organization-a", "PATCH", { universeQuota: 100000 })).status).toBe(403);
  await fixture.asUser("platform-admin", true);
  const response = await fixture.request("/organizations/organization-a", "PATCH", { universeQuota: 5 });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ organization: { universeQuota: 5 } });
});

it("presents a personal organization under its owner's current name", async () => {
  await personalOrganization();
  await fixture.db.update(schema.user).set({ name: "Ada Lovelace" }).where(eq(schema.user.id, "other"));
  await fixture.asUser("other");
  expect((await list()).organizations.find(organization => organization.id === "personal-other")).toMatchObject({ name: "Ada Lovelace", personal: true });
  expect(await (await fixture.request("/organizations/personal-other")).json()).toMatchObject({ organization: { name: "Ada Lovelace" } });
});

it("lets only a deployment administrator create an organization, with Viewer as the member default", async () => {
  await fixture.asUser("organization-admin");
  expect((await fixture.request("/organizations", "POST", { name: "Research", handle: "research" })).status).toBe(403);
  await fixture.asUser("platform-admin", true);
  const response = await fixture.request("/organizations", "POST", { name: "Research", handle: "research", initialAdminUserId: "creator" });
  expect(await response.json()).toMatchObject({ organization: { baseUniverseRole: "viewer", role: "admin", actions: expect.arrayContaining(["managePolicy", "administerUniverses"]) } });
});

it("lets an Organization Admin set what every member holds on its universes", async () => {
  await fixture.asUser("organization-admin");
  const response = await fixture.request("/organizations/organization-a", "PATCH", { baseUniverseRole: null });
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ organization: { baseUniverseRole: null } });
  await fixture.asUser("creator");
  expect((await fixture.request("/organizations/organization-a", "PATCH", { baseUniverseRole: "contributor" })).status).toBe(403);
});

it("tells each caller what it may do in each organization", async () => {
  await fixture.asUser("creator");
  const [organization] = (await list()).organizations;
  expect(organization).toMatchObject({ id: "organization-a", role: "creator", actions: ["createUniverse"] });
});

it("tells a Creator whether the organization has room for another universe", async () => {
  await fixture.asUser("creator");
  const read = async () => ((await (await fixture.request("/organizations/organization-a")).json()) as { organization: Record<string, unknown> }).organization;
  // The Creator is limited by usage it is not shown.
  expect(await read()).toMatchObject({ canCreateUniverse: true });
  expect(await read()).not.toHaveProperty("universeCount");
  await fixture.db.insert(schema.universes).values({ organizationId: "organization-a", name: "Second", handle: "second", lightspeedUniverseId: "33333333-3333-4333-8333-333333333333", createdBy: "creator", runtimeConfiguration: { protected: false } });
  expect(await read()).toMatchObject({ canCreateUniverse: false });
  expect((await list()).organizations.find(organization => organization.id === "organization-a")).toMatchObject({ canCreateUniverse: false });
  await fixture.asUser("viewer");
  expect(await read()).toMatchObject({ canCreateUniverse: false });
});

it("offers an organization's member managers the active people who are not yet members", async () => {
  await personalOrganization();
  await fixture.db.insert(schema.user).values([
    { id: "banned", name: "Banned", email: "banned@example.test", emailVerified: true, banned: true },
    { id: "declared", name: "Declared", email: "declared@example.test", emailVerified: true },
    { id: "ada", name: "Ada", email: "ada@example.test", emailVerified: true },
  ]);
  await fixture.db.update(schema.organization).set({ membershipPolicy: { members: [{ email: "declared@example.test", role: "member" }] } }).where(eq(schema.organization.id, "organization-a"));
  const candidates = async (organizationId: string) => fixture.request(`/api/ui/organizations/${organizationId}/member-candidates`);
  await fixture.asUser("organization-admin");
  const response = await candidates("organization-a");
  expect(response.status).toBe(200);
  const { users } = await response.json() as { users: unknown[] };
  expect(users).toEqual(expect.arrayContaining([{ id: "ada", name: "Ada", email: "ada@example.test" }, { id: "other", name: "other", email: "other@example.test" }]));
  for (const excluded of ["banned", "declared", "owner", "creator", "viewer", "organization-admin"]) expect(users).not.toContainEqual(expect.objectContaining({ id: excluded }));
  expect(users.every(user => Object.keys(user as object).sort().join() === "email,id,name")).toBe(true);
  const names = users.map(user => (user as { name: string }).name);
  expect(names).toEqual([...names].sort((a, b) => a.localeCompare(b)));
  await fixture.asUser("viewer");
  expect((await candidates("organization-a")).status).toBe(403);
  await fixture.asUser("viewer", true);
  expect((await candidates("organization-b")).status).toBe(200);
  // Every user is Admin of their own personal organization; it must not list the deployment.
  await fixture.asUser("other");
  expect((await candidates("personal-other")).status).toBe(409);
});
