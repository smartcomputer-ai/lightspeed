import { afterEach, beforeEach, expect, it } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { organizationFixture } from "../../test/organization-fixture.js";
import { identityEnv } from "../../test/identity-fixture.js";
import { ensurePersonalOrganization } from "../personal-organizations.js";
import { listPlatformSettings, platformSettings, putPlatformSetting, registrationKeysAdminOnly } from "../platform-settings.js";
import { GateRefusal } from "../runtime-client.js";
import { universeForPrincipal } from "./universes.js";
import { serviceUserSubject } from "../../test/subject-fixture.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
beforeEach(async () => { fixture = await organizationFixture(); }, 30000);
afterEach(async () => { await fixture?.postgres.close(); });

type Setting = { key: string; value: unknown; source: string; defaultValue: unknown; environmentVariable: string };
const settings = async () => new Map(((await (await fixture.request("/settings")).json()) as { settings: Setting[] }).settings.map(setting => [setting.key, setting]));
const organization = async (id: string) => ((await (await fixture.request(`/organizations/${id}`)).json()) as { organization: { universeQuota: number; universeQuotaSource: string } }).organization;

it("takes each setting from the environment first, then a value set here, then the default", async () => {
  await fixture.asUser("organization-admin", true);
  const listed = await settings();
  // The fixture's environment turns personal organizations off.
  expect(listed.get("personalOrganizations")).toMatchObject({ value: false, source: "environment", defaultValue: true, environmentVariable: "LIGHTSPEED_PLATFORM_PERSONAL_ORGANIZATIONS" });
  expect(listed.get("sharedUniverseQuota")).toMatchObject({ value: 100, source: "default" });
  const put = await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: 7 });
  expect(put.status).toBe(200);
  expect(await put.json()).toMatchObject({ setting: { key: "sharedUniverseQuota", value: 7, source: "platform" } });
  expect((await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: null })).status).toBe(200);
  expect((await settings()).get("sharedUniverseQuota")).toMatchObject({ value: 100, source: "default" });
});

it("refuses to change a setting the environment holds, a value of the wrong kind, and anyone but a Platform Admin", async () => {
  await fixture.asUser("organization-admin", true);
  expect((await fixture.request("/settings/personalOrganizations", "PUT", { value: true })).status).toBe(409);
  expect((await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: true })).status).toBe(400);
  expect((await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: -1 })).status).toBe(400);
  await fixture.asUser("organization-admin");
  expect((await fixture.request("/settings")).status).toBe(403);
  expect((await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: 7 })).status).toBe(403);
  expect(await fixture.db.select().from(schema.platformSettings)).toEqual([]);
});

it("lets an organization follow the deployment default until it gets its own limit, and return to it", async () => {
  await fixture.asUser("organization-admin", true);
  expect(await organization("organization-b")).toMatchObject({ universeQuota: 100, universeQuotaSource: "deployment" });
  await fixture.request("/settings/sharedUniverseQuota", "PUT", { value: 3 });
  expect(await organization("organization-b")).toMatchObject({ universeQuota: 3, universeQuotaSource: "deployment" });
  expect(await organization("organization-a")).toMatchObject({ universeQuota: 2, universeQuotaSource: "organization" });
  expect((await fixture.request("/organizations/organization-a", "PATCH", { universeQuota: null })).status).toBe(200);
  expect(await organization("organization-a")).toMatchObject({ universeQuota: 3, universeQuotaSource: "deployment" });
});

it("creates personal organizations only while the setting allows it", async () => {
  // The fixture's database, read with an environment that leaves the
  // setting to the stored value.
  const { db } = fixture;
  const env = { ...identityEnv, personalOrganizations: undefined, devSeed: false };
  await db.insert(schema.user).values({ id: "dana", name: "Dana", email: "dana@example.test", emailVerified: true });
  await db.insert(schema.platformSettings).values({ key: "personalOrganizations", value: false });
  expect((await platformSettings(db, env)).personalOrganizations).toBe(false);
  await ensurePersonalOrganization(db, env, "dana");
  expect(await db.select().from(schema.organization).where(eq(schema.organization.personalUserId, "dana"))).toEqual([]);
  await db.delete(schema.platformSettings);
  await ensurePersonalOrganization(db, env, "dana");
  const [created] = await db.select().from(schema.organization).where(eq(schema.organization.personalUserId, "dana"));
  expect(created?.universeQuota).toBeNull();
});

it("reserves minting registration keys to Organization Admins while the setting is on", async () => {
  const canMint = async (user: string, platformAdmin = false) => {
    await fixture.asUser(user, platformAdmin);
    return ((await (await fixture.request("/api/ui/universes/work")).json()) as { canMintRegistrationKeys: boolean }).canMintRegistrationKeys;
  };
  // Off by default: anyone who configures resources mints keys.
  expect(await canMint("owner")).toBe(true);
  expect(await canMint("viewer")).toBe(false);
  await fixture.asUser("organization-admin", true);
  expect((await settings()).get("registrationKeysAdminOnly")).toMatchObject({ value: false, source: "default", environmentVariable: "LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY" });
  expect((await fixture.request("/settings/registrationKeysAdminOnly", "PUT", { value: true })).status).toBe(200);
  // A universe Owner who is not an Organization Admin no longer may.
  expect(await canMint("owner")).toBe(false);
  expect(await canMint("organization-admin")).toBe(true);
  // A Platform Admin holds Organization Admin everywhere.
  expect(await canMint("other", true)).toBe(true);
  await fixture.asUser("owner");
  const listed = (await (await fixture.request("/api/ui/universes")).json()) as { handle: string; canMintRegistrationKeys: boolean }[];
  expect(listed.find(universe => universe.handle === "work")?.canMintRegistrationKeys).toBe(false);
});

it("lets an automation's service user mint registration keys while it is Organization Admin", async () => {
  await fixture.db.insert(schema.platformSettings).values({ key: "registrationKeysAdminOnly", value: true });
  const mints = async (role: "admin" | "member") => {
    const [serviceUser] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: "organization-a", name: `GitOps ${role}`, role }).returning();
    await fixture.db.insert(schema.universeGrants).values({ universeId: fixture.universe.id, serviceUserId: serviceUser!.id, role: "owner" });
    return (await universeForPrincipal(fixture.context, serviceUserSubject(serviceUser!), fixture.universe.id))?.caller.mintsRegistrationKeys;
  };
  expect(await mints("admin")).toBe(true);
  // Owner of the universe alone is not enough.
  expect(await mints("member")).toBe(false);
});

it("lets the environment decide whether only Organization Admins mint registration keys", async () => {
  const { db } = fixture;
  await db.insert(schema.platformSettings).values({ key: "registrationKeysAdminOnly", value: false });
  const fromEnvironment = { ...identityEnv, registrationKeysAdminOnly: true };
  expect(await registrationKeysAdminOnly(db, fromEnvironment)).toBe(true);
  expect(await registrationKeysAdminOnly(db, { ...identityEnv, registrationKeysAdminOnly: undefined })).toBe(false);
  expect((await listPlatformSettings(db, fromEnvironment)).find(setting => setting.key === "registrationKeysAdminOnly")).toMatchObject({ value: true, source: "environment" });
  await expect(putPlatformSetting(db, fromEnvironment, "admin", "registrationKeysAdminOnly", false)).rejects.toBeInstanceOf(GateRefusal);
});
