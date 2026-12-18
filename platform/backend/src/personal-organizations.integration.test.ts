import { afterEach, beforeEach, expect, it } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import type { PlatformOperationParams } from "@lightspeed-ai/platform-shared";
import { identityEnv, identityFixture } from "../test/identity-fixture.js";
import { userSubject } from "../test/subject-fixture.js";
import { admitCompanyIdentity, companyProviderId } from "./company-identity.js";
import type { ServerEnv } from "./env.js";
import { ensurePersonalOrganization, ensurePersonalOrganizationForOwner } from "./personal-organizations.js";

type Personal = PlatformOperationParams<"platform/organizations/ensure-personal">["personal"];
const oidc = identityEnv.oidc!;
const env: ServerEnv = { ...identityEnv, adminEmail: null, oidc: { ...oidc, bindingMode: "email" } };
const profile = { name: "Alice", email: "ALICE@example.test" };
const identity = { issuer: oidc.issuer, subject: "subject-1" };
const admin = userSubject("admin", true);
let fixture: Awaited<ReturnType<typeof identityFixture>>;
beforeEach(async () => { fixture = await identityFixture(env); }, 30_000);
afterEach(async () => { await fixture?.postgres.close(); });

function ensure(personal: Personal, handle = "personal-alice", dryRun = false, settings = env) {
  return ensurePersonalOrganizationForOwner({ ...fixture, env: settings, pool: {} as never }, admin, { handle, personal, dryRun });
}
const users = () => fixture.db.select().from(schema.user);
const organizations = () => fixture.db.select().from(schema.organization);

it("previews without writes, then converges on one pending company owner without admitting them", async () => {
  expect(await ensure(profile, "personal-alice", true)).toEqual({ handle: "personal-alice", organizationId: null, created: true });
  expect(await users()).toEqual([]);
  expect(await organizations()).toEqual([]);
  expect(await fixture.db.select().from(schema.identityAudit)).toEqual([]);

  const writes = await Promise.all([ensure(profile), ensure(profile)]);
  expect(writes.map(r => r.created).sort()).toEqual([false, true]);
  const { organizationId } = writes[0]!;
  expect(writes[1]!.organizationId).toBe(organizationId);
  const [owner] = await users();
  expect(owner).toMatchObject({
    email: "alice@example.test", externalId: null, expectedIssuer: oidc.issuer,
    oidcSubject: null, companyAdmitted: false, emailVerified: false, provisioningRevision: 1, role: "user",
  });
  expect(await fixture.db.select().from(schema.account)).toEqual([]);
  expect(await organizations()).toMatchObject([{ id: organizationId, personalUserId: owner!.id, defaultProtected: false, universeQuota: null }]);
  expect(await fixture.db.select().from(schema.member)).toMatchObject([{ organizationId, userId: owner!.id, role: "admin" }]);
  for (const personal of [{ ...profile, name: "Another Name" }, { userId: owner!.id }]) {
    expect(await ensure(personal)).toEqual({ organizationId, created: false, handle: "personal-alice" });
  }
  await expect(ensure({ externalId: "personal:personal-alice" })).rejects.toMatchObject({ status: 404 });
  expect(await users()).toEqual([owner]);
  const audits = await fixture.db.select().from(schema.identityAudit);
  expect(audits).toHaveLength(2);
  expect(audits).toEqual(expect.arrayContaining([
    expect.objectContaining({ actorId: admin.actorId, action: "user.provision", targetId: owner!.id }),
    expect.objectContaining({ actorId: admin.actorId, action: "organization.create", targetId: organizationId }),
  ]));
});

it("reuses a signed-in person's canonical organization without adopting or renaming the account", async () => {
  const login = await admitCompanyIdentity(fixture.db, env.oidc!, { iss: oidc.issuer, sub: identity.subject, email: profile.email },
    { admitted: true, admin: false });
  const userId = login!.userId;
  await ensurePersonalOrganization(fixture.db, env, userId);
  const [org] = await organizations();
  const before = await users();
  const expected = { organizationId: org!.id, handle: org!.slug, created: false };
  expect(await ensure(profile, "alias", true)).toEqual(expected);
  expect(await ensure(profile, "alias")).toEqual(expected);
  expect(await ensure({ email: profile.email }, "alias", false, identityEnv)).toEqual(expected);
  expect(await ensure(identity, "alias")).toEqual(expected);
  await expect(ensure({ ...identity, issuer: "https://other.example" })).rejects.toMatchObject({ status: 404 });
  await expect(ensure({ ...identity, subject: "Subject-1" })).rejects.toMatchObject({ status: 404 });
  expect(await ensure({ userId }, "alias", false, { ...env, personalOrganizations: false })).toEqual(expected);
  await expect(ensure({ ...profile, externalId: "new-id" })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ ...profile, identity: { ...identity, subject: "other" } })).rejects.toMatchObject({ status: 409 });
  expect(await users()).toEqual(before);
  expect(await organizations()).toEqual([org]);
});

it("protects an existing owner and rolls back provisioning when a handle is taken", async () => {
  await ensure(profile);
  await fixture.db.insert(schema.organization).values({ id: "shared", name: "Shared", slug: "shared", createdAt: new Date() });
  const original = await users();
  const other = { email: "other@example.test", name: "Other", externalId: "directory-2" };
  for (const preview of [true, false]) {
    await expect(ensure(other, "personal-alice", preview)).rejects.toMatchObject({ status: 409 });
    await expect(ensure(other, "shared", preview)).rejects.toMatchObject({ status: 409 });
    await expect(ensure(profile, "shared", preview)).rejects.toMatchObject({ status: 409 });
    await expect(ensure(other, "available", preview, { ...env, personalOrganizations: false })).rejects.toMatchObject({ status: 409 });
  }
  expect(await users()).toEqual(original);
  expect(await fixture.db.select().from(schema.identityAudit)).toHaveLength(2);
});

it("pre-binds exact identities and accepts a directory external ID for claim binding", async () => {
  const claim = { ...env, oidc: { ...oidc, bindingMode: "claim" as const, bindingClaim: "employee" } };
  await expect(ensure(profile, "exact", false, identityEnv)).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ ...profile, identity: { ...identity, issuer: "https://other.example" } }, "exact")).rejects.toMatchObject({ status: 409 });
  await expect(ensure(profile, "claim", false, claim)).rejects.toMatchObject({ status: 409 });
  expect(await users()).toEqual([]);

  const exact = { ...profile, identity };
  await expect(ensure(identity, "exact", false, identityEnv)).rejects.toMatchObject({ status: 404 });
  const created = await ensure(exact, "exact", false, identityEnv);
  expect(await ensure(identity, "alias", false, identityEnv)).toEqual({ ...created, created: false });
  expect(await ensure(exact, "exact", false, identityEnv)).toEqual({ ...created, created: false });
  expect(await fixture.db.select().from(schema.account)).toMatchObject([{ accountId: identity.subject, providerId: companyProviderId(oidc) }]);
  await expect(ensure({ ...exact, email: "bob@example.test" }, "changed", true, identityEnv)).rejects.toMatchObject({ status: 409 });
  const employee = { email: "bob@example.test", name: "Bob", externalId: "employee-2" };
  const second = await ensure(employee, "claim", false, claim);
  expect(await ensure({ externalId: employee.externalId }, "claim")).toEqual({ ...second, created: false });
});

it("refuses missing, suspended and emergency owners, untrusted email matches and ambiguous user references", async () => {
  await fixture.db.insert(schema.user).values([
    { id: "local", ...profile },
    { id: "emergency", name: "Admin", email: "admin@example.test", emergencyAdmin: true },
    { id: "suspended", name: "Suspended", email: "suspended@example.test", banned: true },
    { id: "other", name: "Other", email: "other@example.test", identitySource: "company", oidcIssuer: oidc.issuer, oidcSubject: "other" },
  ]);
  await expect(ensure({ userId: "missing" })).rejects.toMatchObject({ status: 404 });
  await expect(ensure({ externalId: "missing" })).rejects.toMatchObject({ status: 404 });
  await expect(ensure({ userId: "emergency" })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ userId: "suspended" })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ ...profile, email: profile.email.toLowerCase() })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ ...profile, email: "other@example.test" })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ email: "other@example.test" })).rejects.toMatchObject({ status: 409 });
  await expect(ensure({ email: profile.email })).rejects.toMatchObject({ status: 409 });
  expect(await organizations()).toEqual([]);
  await fixture.db.update(schema.user).set({ emailVerified: true }).where(eq(schema.user.id, "local"));
  const local = await ensure({ email: profile.email.toLowerCase() }, "personal-alice", true, { ...env, oidc: null });
  expect(local.created).toBe(true);
  await Promise.all([ensure({ userId: "local" }), ensurePersonalOrganization(fixture.db, env, "local")]);
  expect(await organizations()).toMatchObject([{ personalUserId: "local" }]);
  expect(await fixture.db.select().from(schema.member).where(eq(schema.member.userId, "local"))).toHaveLength(1);
});
