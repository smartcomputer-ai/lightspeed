import { and, eq, gt, isNotNull, isNull, like, or, sql } from "drizzle-orm";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import type { USER_OPERATIONS, PlatformOperationParams, PlatformUserView } from "@lightspeed-ai/platform-shared";
import { administersDeployment, type AuthContext } from "./auth-context.js";
import { companyProviderId, revokeCompanyCredentials } from "./company-identity.js";
import type { AppContext } from "./context.js";
import { auditAsSubject } from "./identity-audit.js";
import { GateRefusal } from "./runtime-client.js";

const { user, account } = schema;
type User = typeof user.$inferSelect;
type Tx = Parameters<Parameters<Db["transaction"]>[0]>[0];
type Put = PlatformOperationParams<"platform/users/put">;
type Change = PlatformOperationParams<"platform/users/reset-identity" | "platform/users/suspend" | "platform/users/restore">;

function view(row: User): PlatformUserView {
  const identitySource = row.identitySource === "company" ? "company" : "local";
  const identity = row.oidcIssuer !== null && row.oidcSubject !== null
    ? { issuer: row.oidcIssuer, subject: row.oidcSubject } : null;
  return {
    id: row.id, name: row.name, email: row.email, emailVerified: row.emailVerified,
    role: row.role ?? "user", emergencyAdmin: row.emergencyAdmin, identitySource,
    externalId: row.externalId, suspended: !!row.banned, identity,
    bindingState: identitySource === "local" ? "local" : identity ? "bound" : "unbound",
    expectedIssuer: row.expectedIssuer, revision: row.provisioningRevision,
    providerCheckedAt: row.providerCheckedAt?.toISOString() ?? null,
    createdAt: row.createdAt.toISOString(), provisionedAt: row.provisionedAt?.toISOString() ?? null,
  };
}

async function list(db: Db, input: PlatformOperationParams<"platform/users/list">) {
  const limit = input.limit ?? 100;
  const contains = (column: typeof user.email | typeof user.name | typeof user.externalId) =>
    sql`strpos(lower(${column}), lower(${input.search})) > 0`;
  const rows = await db.select().from(user).where(and(
    input.cursor ? gt(user.id, input.cursor) : undefined,
    input.identitySource ? eq(user.identitySource, input.identitySource) : undefined,
    input.bindingState ? input.bindingState === "local" ? eq(user.identitySource, "local")
      : and(eq(user.identitySource, "company"), input.bindingState === "bound" ? isNotNull(user.oidcSubject) : isNull(user.oidcSubject)) : undefined,
    input.status ? sql`coalesce(${user.banned}, false) = ${input.status === "suspended"}` : undefined,
    input.email ? eq(sql`lower(${user.email})`, input.email.toLowerCase()) : undefined,
    input.externalId ? eq(user.externalId, input.externalId) : undefined,
    input.search ? or(contains(user.email), contains(user.name), contains(user.externalId)) : undefined,
  )).orderBy(user.id).limit(limit + 1);
  return { users: rows.slice(0, limit).map(view), nextCursor: rows.length > limit ? rows[limit - 1]!.id : null };
}

function checkTarget(row: User | undefined, revision?: number): asserts row is User {
  if (!row) throw new GateRefusal(404, "User not found");
  if (row.identitySource !== "company" || row.emergencyAdmin) throw new GateRefusal(409, "Only company users can be managed");
  if (revision !== undefined && row.provisioningRevision !== revision) throw new GateRefusal(409, "User revision changed");
}

function binding(env: AppContext["env"], identity?: Put["identity"]) {
  const config = env.oidc;
  if (!config) throw new GateRefusal(409, "Company sign-in is not configured");
  if (identity && identity.issuer !== config.issuer) throw new GateRefusal(409, "Identity issuer does not match company sign-in");
  return {
    oidcIssuer: identity?.issuer ?? null, oidcSubject: identity?.subject ?? null,
    expectedIssuer: identity ? null : config.issuer,
  };
}

async function linkAccount(tx: Tx, env: AppContext["env"], row: User) {
  if (row.oidcSubject !== null) {
    await tx.insert(account).values({
      id: crypto.randomUUID(), userId: row.id, providerId: companyProviderId(env.oidc!), accountId: row.oidcSubject,
    });
  }
}

/** Insert only. A concurrent writer may have claimed an identifier, in
 * which case the caller must resolve the existing record under lock. */
export async function insertCompanyUser(tx: Tx, env: AppContext["env"], auth: AuthContext,
  input: Pick<Put, "name" | "email" | "identity"> & { externalId?: string }) {
  const [created] = await tx.insert(user).values({
    id: crypto.randomUUID(), name: input.name, email: input.email.toLowerCase(), externalId: input.externalId,
    identitySource: "company", role: "user", provisionedAt: new Date(), provisioningRevision: 1,
    ...binding(env, input.identity),
  }).onConflictDoNothing().returning();
  if (created) {
    await linkAccount(tx, env, created);
    await auditAsSubject(tx, auth, { action: "user.provision", targetId: created.id, details: { revision: "1" } });
  }
  return created;
}

async function put(tx: Tx, env: AppContext["env"], auth: AuthContext, input: Put) {
  const { externalId, name, identity, adoptUserId, expectedRevision } = input;
  const email = input.email.toLowerCase();
  // Legacy local accounts may have mixed-case addresses. The database
  // unique constraint handles concurrent writes of normalized addresses.
  const [collision] = await tx.select({ id: user.id, externalId: user.externalId }).from(user)
    .where(and(eq(sql`lower(${user.email})`, email), sql`${user.email} <> ${email}`)).limit(1);
  if (collision && (adoptUserId ? collision.id !== adoptUserId : collision.externalId !== externalId)) {
    throw new GateRefusal(409, "Email already assigned");
  }
  if (!adoptUserId && expectedRevision === undefined) {
    const created = await insertCompanyUser(tx, env, auth, input);
    if (created) return { user: view(created), created: true };
  }

  const [row] = await tx.select().from(user).where(adoptUserId
    ? eq(user.id, adoptUserId) : eq(user.externalId, externalId)).for("update");
  if (!row && !adoptUserId) throw new GateRefusal(409, "User does not match directory reference");
  checkTarget(row, expectedRevision);
  if (row.externalId !== null && row.externalId !== externalId) throw new GateRefusal(409, "Directory reference already assigned");
  if (identity && (row.oidcIssuer !== identity.issuer || row.oidcSubject !== identity.subject)) {
    throw new GateRefusal(409, "Changing an identity requires an explicit reset");
  }
  // A pending email can decide who claims this account. Once bound, only
  // the provider can refresh the profile, even on a directory replay.
  const bound = row.oidcSubject !== null;
  const emailChanged = row.email.toLowerCase() !== email;
  if (emailChanged && (bound || adoptUserId)) throw new GateRefusal(409, "Email must match the existing company account");
  if (emailChanged && expectedRevision === undefined) throw new GateRefusal(409, "Changing a pending email requires expectedRevision");
  if (row.externalId === externalId && (bound || row.name === name) && !emailChanged) {
    return { user: view(row), created: false };
  }
  const [updated] = await tx.update(user).set({
    externalId, provisionedAt: row.provisionedAt ?? new Date(),
    ...(bound ? {} : { name }),
    provisioningRevision: row.provisioningRevision + 1,
    ...(emailChanged ? { email, emailVerified: false } : {}),
  }).where(eq(user.id, row.id)).returning();
  await auditAsSubject(tx, auth, {
    action: row.externalId === null ? "user.adopt" : "user.provision", targetId: row.id,
    details: { revision: String(updated!.provisioningRevision) },
  });
  return { user: view(updated!), created: false };
}

async function change(tx: Tx, env: AppContext["env"], auth: AuthContext,
  method: "platform/users/reset-identity" | "platform/users/suspend" | "platform/users/restore", input: Change) {
  const [row] = await tx.select().from(user).where(eq(user.id, input.userId)).for("update");
  checkTarget(row, input.expectedRevision);
  const reset = method === "platform/users/reset-identity";
  const suspend = method === "platform/users/suspend";
  if ((reset || suspend) && auth.principal.kind === "user" && auth.principal.id === row.id) {
    throw new GateRefusal(403, reset ? "Cannot reset your own identity" : "Cannot suspend yourself");
  }
  if (reset && env.oidc?.bindingMode === "claim" && !row.externalId) {
    throw new GateRefusal(409, "Claim binding requires an externalId. Adopt this company user before resetting their identity.");
  }
  if (!reset && !!row.banned === suspend) return { user: view(row) };

  const [updated] = await tx.update(user).set({
    provisioningRevision: row.provisioningRevision + 1, accessVersion: row.accessVersion + 1,
    ...(reset ? {
      ...binding(env, "identity" in input ? input.identity : undefined),
      provisionedAt: row.provisionedAt ?? new Date(), emailVerified: false, image: null,
    } : { banned: suspend, banReason: suspend ? input.reason : null, banExpires: null }),
    companyAdmitted: false, role: "user", directoryGroups: [], providerCheckedAt: null,
  }).where(eq(user.id, row.id)).returning();
  if (reset) {
    await tx.delete(account).where(and(eq(account.userId, row.id), like(account.providerId, "company-%")));
    await linkAccount(tx, env, updated!);
  }
  await revokeCompanyCredentials(tx, row.id);
  await auditAsSubject(tx, auth, {
    action: reset ? "user.reset_identity" : suspend ? "user.suspend" : "user.reinstate",
    targetId: row.id, details: { reason: input.reason, revision: String(updated!.provisioningRevision) },
  });
  return { user: view(updated!) };
}

export async function handleUserOperation(ctx: AppContext, auth: AuthContext, method: keyof typeof USER_OPERATIONS, params: Record<string, unknown>) {
  const action = method === "platform/users/reset-identity" ? "resetCompanyIdentities" : "provisionCompanyUsers";
  if (!administersDeployment(auth, action)) throw new GateRefusal(403, `Deployment permission required: ${action}`);
  if (method === "platform/users/list") return list(ctx.db, params as PlatformOperationParams<typeof method>);
  if (method === "platform/users/get") {
    const input = params as PlatformOperationParams<typeof method>;
    const [row] = await ctx.db.select().from(user).where(input.userId
      ? eq(user.id, input.userId) : eq(user.externalId, input.externalId!));
    if (!row) throw new GateRefusal(404, "User not found");
    return { user: view(row) };
  }
  try {
    return await ctx.db.transaction(tx => method === "platform/users/put"
      ? put(tx, ctx.env, auth, params as Put)
      : change(tx, ctx.env, auth, method, params as Change));
  } catch (error) {
    const failure = error as { code?: string; cause?: { code?: string } };
    const code = failure.cause?.code ?? failure.code;
    if (code === "40001" || code === "40P01") throw new GateRefusal(409, "Concurrent directory change, read the user again");
    if (code === "23505") {
      throw new GateRefusal(409, "Directory reference, email or identity already assigned");
    }
    throw error;
  }
}
