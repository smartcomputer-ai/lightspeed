import { afterEach, beforeEach, expect, it } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { organizationFixture } from "../../test/organization-fixture.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
beforeEach(async () => { fixture = await organizationFixture(); }, 30000);
afterEach(async () => { await fixture?.postgres.close(); });

const people = async (ids: string[]) => {
  const response = await fixture.request(`/api/ui/universes/${fixture.universe.id}/people?ids=${ids.map(encodeURIComponent).join(",")}`);
  return { status: response.status, body: await response.json() as { people?: Array<Record<string, string>> } };
};
const named = (body: { people?: Array<Record<string, string>> }) => Object.fromEntries((body.people ?? []).map(person => [person.id, person.name]));

it("names people with a role in the universe, by name and kind only", async () => {
  await fixture.db.update(schema.user).set({ name: "Owner Person" }).where(eq(schema.user.id, "owner"));
  await fixture.asUser("viewer");
  const { status, body } = await people(["owner", "viewer", "creator", "organization-admin"]);
  expect(status).toBe(200);
  expect(named(body)).toEqual({ owner: "Owner Person", viewer: "viewer", creator: "creator", "organization-admin": "organization-admin" });
  expect(body.people!.find(person => person.id === "owner")).toEqual({ id: "owner", name: "Owner Person", kind: "user" });
  expect(JSON.stringify(body)).not.toContain("@example.test");
});

it("omits unknown and unrelated IDs instead of refusing them", async () => {
  await fixture.asUser("viewer");
  const { status, body } = await people(["other", "nobody", "serviceUser:not-a-uuid", "owner"]);
  expect(status).toBe(200);
  expect(named(body)).toEqual({ owner: "owner" });
});

it("stops naming organization members who lose their way into the universe", async () => {
  await fixture.db.update(schema.organization).set({ baseUniverseRole: null }).where(eq(schema.organization.id, "organization-a"));
  await fixture.asUser("viewer");
  // The Creator has no grant of its own and the organization's base role is gone.
  expect(named((await people(["creator", "owner"])).body)).toEqual({ owner: "owner" });
  // A grant keeps a person named after they leave the organization: their messages remain.
  await fixture.db.delete(schema.member).where(eq(schema.member.userId, "owner"));
  expect(named((await people(["owner"])).body)).toEqual({ owner: "owner" });
});

it("names service users of the organization that hold a grant here", async () => {
  const [granted, ungranted] = await fixture.db.insert(schema.serviceUsers).values([
    { organizationId: "organization-a", name: "Release bot" }, { organizationId: "organization-a", name: "Idle bot" },
  ]).returning();
  const [elsewhere] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: "organization-b", name: "Other bot" }).returning();
  await fixture.db.insert(schema.universeGrants).values({ universeId: fixture.universe.id, serviceUserId: granted!.id, role: "contributor" });
  await fixture.db.insert(schema.universeGrants).values({ universeId: fixture.universe.id, serviceUserId: elsewhere!.id, role: "viewer" });
  await fixture.asUser("viewer");
  const ids = [granted!, ungranted!, elsewhere!].map(serviceUser => `serviceUser:${serviceUser.id}`);
  const { body } = await people(ids);
  expect(body.people).toEqual([{ id: ids[0], name: "Release bot", kind: "serviceUser" }]);
});

it("needs access to the universe and caps one lookup at 100 IDs", async () => {
  await fixture.asUser("other");
  expect((await people(["owner"])).status).toBe(404);
  await fixture.asUser("viewer");
  const ids = Array.from({ length: 101 }, (_, index) => `user-${index}`);
  expect((await people(ids)).status).toBe(400);
  expect((await people(ids.slice(0, 100))).status).toBe(200);
  expect((await people([])).body).toEqual({ people: [] });
});
