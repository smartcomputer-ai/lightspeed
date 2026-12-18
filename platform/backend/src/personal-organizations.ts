import { randomUUID } from "node:crypto";
import { and, eq, or, sql, type SQL } from "drizzle-orm";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import type { PlatformOperationParams } from "@lightspeed-ai/platform-shared";
import { auditAsSubject, auditIdentity } from "./identity-audit.js";
import type { AuthContext } from "./auth-context.js";
import type { AppContext } from "./context.js";
import type { ServerEnv } from "./env.js";
import { developmentOrganizationId } from "./development-seed.js";
import { matchesPerson } from "./organization-access.js";
import { platformSettings } from "./platform-settings.js";
import { GateRefusal } from "./runtime-client.js";
import { insertCompanyUser } from "./user-provisioning.js";

type Tx = Parameters<Parameters<Db["transaction"]>[0]>[0];
type Ensure = PlatformOperationParams<"platform/organizations/ensure-personal">;
type User = typeof schema.user.$inferSelect;

/** Both first sign-in and provisioning hold the owner's row lock. */
async function createPersonalOrganization(tx: Tx, owner: User, handle?: string) {
  const id = randomUUID();
  await tx.insert(schema.organization).values({
    id, name: owner.name, slug: handle ?? `personal-${id}`, personalUserId: owner.id,
    defaultProtected: false, requireProtected: false, createdAt: new Date(),
  });
  await tx.insert(schema.member).values({ id: randomUUID(), organizationId: id, userId: owner.id, role: "admin", createdAt: new Date() });
  return id;
}

/** Serialize on the user so concurrent sign-ins create one durable personal organization. */
export async function ensurePersonalOrganization(db: Db, env: ServerEnv, userId: string): Promise<void> {
  const { personalOrganizations } = await platformSettings(db, env);
  if (!personalOrganizations && !env.devSeed) return;
  await db.transaction(async (tx) => {
    const [user] = await tx.select().from(schema.user).where(eq(schema.user.id, userId)).for("update");
    if (!user || user.banned || (user.identitySource === "company" && !user.companyAdmitted)) return;
    if (env.devSeed) {
      const [development] = await tx.select().from(schema.organization).where(eq(schema.organization.id, developmentOrganizationId));
      const [provisioned] = await tx.select({ id: schema.identityAudit.id }).from(schema.identityAudit)
        .where(and(eq(schema.identityAudit.action, "organization.development_admission"), eq(schema.identityAudit.targetId, userId))).limit(1);
      if (development && !provisioned) {
        await tx.insert(schema.member).values({ id: randomUUID(), organizationId: development.id, userId, role: "creator", createdAt: new Date() })
          .onConflictDoNothing({ target: [schema.member.organizationId, schema.member.userId] });
        // This durable admission marker prevents later membership removal from being undone.
        await auditIdentity(tx, { actorId: userId, action: "organization.development_admission", targetId: userId, details: { organizationId: development.id } });
      }
    }
    if (!personalOrganizations) return;
    const [existing] = await tx.select({ id: schema.organization.id }).from(schema.organization)
      .where(eq(schema.organization.personalUserId, userId));
    if (!existing) await createPersonalOrganization(tx, user);
  });
}

/** Provision a missing profile only. A declaration cannot rename, adopt,
 * reset or admit an existing person, even when it supplies their email. */
async function resolveOwner(tx: Tx, env: ServerEnv, auth: AuthContext, { personal }: Ensure, create: boolean) {
  const { user } = schema;
  const lookup = (condition: SQL | undefined) => {
    const query = tx.select().from(user).where(condition).orderBy(user.id);
    return create ? query.for("update") : query;
  };
  if (!("email" in personal)) {
    const key = "userId" in personal ? eq(user.id, personal.userId)
      : "externalId" in personal ? eq(user.externalId, personal.externalId)
      : and(eq(user.oidcIssuer, personal.issuer), eq(user.oidcSubject, personal.subject));
    const [existing] = await lookup(key);
    if (!existing || !matchesPerson(personal, existing)) {
      throw new GateRefusal(404, "Personal organization owner not found");
    }
    return existing;
  }

  const { oidc } = env;
  const { identity, externalId } = personal;

  // Resolve every supplied identifier together. Only a directory can assign
  // an external ID, since a membership policy can grant access by that ID.
  const email = personal.email.toLowerCase();
  const identifiers = or(
    eq(sql`lower(${user.email})`, email), externalId ? eq(user.externalId, externalId) : undefined,
    identity ? and(eq(user.oidcIssuer, identity.issuer), eq(user.oidcSubject, identity.subject)) : undefined,
  );
  let matches = await lookup(identifiers);
  // A verified address can identify an existing member independently of
  // how new company accounts bind at first sign-in.
  const [existing] = matches;
  if (!personal.externalId && !identity && matches.length === 1 && existing && matchesPerson({ email }, existing) &&
      (existing.identitySource === "local" || existing.oidcIssuer === oidc?.issuer)) {
    return existing;
  }
  if (!oidc) throw new GateRefusal(409, "Company sign-in is not configured");
  if (identity && identity.issuer !== oidc.issuer) throw new GateRefusal(409, "Identity issuer does not match company sign-in");
  const mode = oidc.bindingMode ?? "exact";
  if (mode === "claim" && !personal.externalId) throw new GateRefusal(409, "Claim binding requires a directory externalId");
  if (mode === "exact" && !identity) throw new GateRefusal(409, "Exact binding requires the owner's issuer and subject or an existing user reference");
  if (!matches.length) {
    if (!create) return undefined;
    const inserted = await insertCompanyUser(tx, env, auth, { ...personal, name: personal.name ?? email });
    if (inserted) return inserted;
    // Sign-in or another writer won the unique-index race.
    matches = await lookup(identifiers);
  }
  const [owner] = matches;
  if (!owner || matches.length !== 1 || owner.identitySource !== "company" ||
      (owner.oidcIssuer ?? owner.expectedIssuer) !== oidc.issuer || owner.email.toLowerCase() !== email ||
      (externalId && !matchesPerson({ externalId }, owner)) ||
      (identity && !matchesPerson(identity, owner))) {
    throw new GateRefusal(409, "The identifiers do not match a single company user");
  }
  if (!personal.externalId && !identity && owner.oidcSubject !== null && !owner.emailVerified) {
    throw new GateRefusal(409, "The owner must sign in again with a trusted email or be identified by user ID");
  }
  return owner;
}

/** The personal organization belongs to the person, not its declaration.
 * Reuse the original handle if sign-in already created it. */
export async function ensurePersonalOrganizationForOwner(ctx: AppContext, auth: AuthContext, input: Ensure) {
  return ctx.db.transaction(async tx => {
    const { personalOrganizations } = await platformSettings(tx, ctx.env);
    const owner = await resolveOwner(tx, ctx.env, auth, input, personalOrganizations && !input.dryRun);
    if (owner?.banned || owner?.emergencyAdmin) throw new GateRefusal(409, "Cannot provision a suspended user or emergency administrator");
    const { organization } = schema;
    const [existing, other] = await tx.select({ id: organization.id, handle: organization.slug, owner: organization.personalUserId })
      .from(organization).where(or(eq(organization.slug, input.handle), owner ? eq(organization.personalUserId, owner.id) : undefined));
    if (existing) {
      if (!owner || other || existing.owner !== owner.id) throw new GateRefusal(409, "Organization handle already belongs to another organization");
      return { organizationId: existing.id, handle: existing.handle, created: false };
    }
    if (!personalOrganizations) throw new GateRefusal(409, "Personal organization creation is disabled");
    if (input.dryRun) return { organizationId: null, handle: input.handle, created: true };
    if (!owner) throw new GateRefusal(409, "Personal organization owner could not be resolved");
    const organizationId = await createPersonalOrganization(tx, owner, input.handle);
    await auditAsSubject(tx, auth, { action: "organization.create", targetId: organizationId, details: { personalUserId: owner.id } });
    return { organizationId, handle: input.handle, created: true };
  });
}
