import { z } from "zod";
import { Hono, type Context } from "hono";
import { HTTPException } from "hono/http-exception";
import { and, count, eq, inArray, isNull, ne, sql } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { oauthAppCreateSchema, ORGANIZATION_ROLES, PLATFORM_OPERATIONS, USER_OPERATIONS, type OrganizationRole, type PlatformSettings, type PlatformOperationId, type PlatformOperationParams, type PrincipalRef, type UniverseAction, type UniverseDocumentContent } from "@lightspeed-ai/platform-shared";
import type { AppContext, ApiVariables } from "../context.js";
import { administersDeployment, deploymentAllows, enforceRestrictions, getAuth, type AuthContext } from "../auth-context.js";
import { organizationForPrincipal, listOrganizationsForPrincipal, declaredPrincipalRole, refusePersonalOrganization, requireMembershipAuthority, requireOrganizationAction, usableAdminRemains, usableIdentity, withOwnerNames, type OrganizationAccess } from "../organization-access.js";
import { handleUserOperation } from "../user-provisioning.js";
import { ensurePersonalOrganizationForOwner } from "../personal-organizations.js";
import { listDirectoryServiceUsers, listFederatedCredentials, putFederatedCredential, deleteFederatedCredential } from "../federated-credentials.js";
import { auditAsSubject } from "../identity-audit.js";
import { createOAuthApp, deleteOAuthApp, listOAuthApps, putOAuthApp, readOAuthApp, rotateOAuthAppSecret, updateOAuthApp } from "../oauth-apps.js";
import { effectiveUniverseQuota, listPlatformSettings, platformSettings, putPlatformSetting } from "../platform-settings.js";
import { deploymentClient, GateRefusal } from "../runtime-client.js";
import { isUniverseHandleViolation, universeHandleTakenMessage } from "../universe-handles.js";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import { policyBody, problem } from "../runtime-http.js";
import { listProviderRules, putProviderRules, readProviderRules, readUniverseProviders, putUniverseProviders } from "../environment-provider-attachments.js";
import { listVaultRules, managedUniverse, putUniverseVaultChoices, putVaultRules, readUniverseVaultChoices, readVaultRules } from "../vault-attachments.js";
import { applyTemplate, applyUniverseTemplates, deleteTemplate, deleteUniverseDocument, listTemplates, putTemplate, putUniverseDocument, putUniverseTemplates, readTemplate, readUniverseDocument, readUniverseTemplates } from "../templates.js";
import { activeGrantIds, universeView, adoptManagedUniverse, createManagedUniverse, membershipUniverse, requireOrganizationPrincipal, listUniverseAccesses, universeForPrincipal, updateUniverseLifecycle, type GrantScope, type UniverseAccess, type UniverseReference } from "./universes.js";

type ApiContext = Context<{ Variables: ApiVariables }>;
/** Usage and policy are administration details: only a caller who may manage the organization's policy sees them. */
function organizationView(organization: typeof schema.organization.$inferSelect, access: Pick<OrganizationAccess, "role" | "actions" | "member">, universeCount: number, settings: PlatformSettings) { return { id: organization.id, name: organization.name, handle: organization.slug, personal: organization.personalUserId !== null, role: access.role, direct: access.member, actions: [...access.actions], universeQuota: effectiveUniverseQuota(organization, settings), universeQuotaSource: organization.universeQuota === null ? "deployment" as const : "organization" as const, canCreateUniverse: access.actions.has("createUniverse") && universeCount < effectiveUniverseQuota(organization, settings), baseUniverseRole: organization.baseUniverseRole, defaultProtected: organization.defaultProtected, requireProtected: organization.requireProtected, createdAt: organization.createdAt, ...(access.actions.has("managePolicy") ? { universeCount, membershipPolicy: organization.membershipPolicy } : {}) }; }
/** The same allocation the universe quota is enforced against: every row, including provisioning and deleting universes. */
async function universeCounts(db: AppContext["db"], organizationIds: string[]) {
  if (!organizationIds.length) return new Map<string, number>();
  const rows = await db.select({ organizationId: schema.universes.organizationId, total: count() }).from(schema.universes)
    .where(inArray(schema.universes.organizationId, organizationIds)).groupBy(schema.universes.organizationId);
  return new Map(rows.map(row => [row.organizationId, row.total]));
}
/** Usage is counted for those who see it (policy managers) and those it limits (creators). */
function countsUniverses(access: Pick<OrganizationAccess, "actions">) { return access.actions.has("managePolicy") || access.actions.has("createUniverse"); }
async function universeCount(db: AppContext["db"], organizationId: string) { return (await universeCounts(db, [organizationId])).get(organizationId) ?? 0; }
function serviceUserView(serviceUser: typeof schema.serviceUsers.$inferSelect) { return { id: serviceUser.id, organizationId: serviceUser.organizationId, name: serviceUser.name, enabled: serviceUser.enabled, role: serviceUser.role, createdAt: serviceUser.createdAt }; }

/** The people an organization's member managers may add: every active user
 * who is not yet a member, manually or by declaration. A personal
 * organization is refused, since its owner manages its members and would
 * otherwise be able to list every user. Only names and emails leave. */
export async function organizationMemberCandidates(ctx: AppContext, auth: AuthContext, organizationId: string) {
  const access = await requireOrganizationAction(ctx, auth, organizationId, "manageMembers");
  await refusePersonalOrganization(ctx.db, organizationId, "members");
  const rows = await ctx.db.select({ user: schema.user, membership: schema.member.id }).from(schema.user)
    .leftJoin(schema.member, and(eq(schema.member.userId, schema.user.id), eq(schema.member.organizationId, organizationId)));
  return rows
    .filter(({ user, membership }) => !user.banned && membership === null && declaredPrincipalRole(access.organization.membershipPolicy, user, ORGANIZATION_ROLES) === undefined)
    .map(({ user }) => ({ id: user.id, name: user.name, email: user.email }))
    .sort((a, b) => a.name.localeCompare(b.name) || a.email.localeCompare(b.email));
}

/** Browser-only organization operations that are not part of the Platform API. */
export function organizationUiRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.post("/organizations/:organizationId/applications/:appId/oauth", async c => {
    const id = z.uuid().safeParse(c.req.param("appId"));
    if (!id.success) return problem(c, 400, "invalidRequest", "Invalid application ID");
    let body;
    try { body = await policyBody(c.req.raw); }
    catch (error) {
      if (error instanceof HTTPException) throw error;
      return problem(c, 400, "invalidRequest", "JSON object required");
    }
    const input = oauthAppCreateSchema.safeParse(body);
    if (!input.success) return problem(c, 400, "invalidRequest", input.error.issues[0]!.message);
    return c.json(await createOAuthApp(ctx, getAuth(c), c.req.param("organizationId"), input.data, id.data), 201);
  });
  app.get("/organizations/:organizationId/member-candidates", async c => c.json({ users: await organizationMemberCandidates(ctx, getAuth(c), c.req.param("organizationId")) }));
  return app;
}

export function platformRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.onError((error, c) => {
    if (error instanceof HTTPException || error instanceof GateRefusal) return problem(c, error.status, error.status === 404 ? "notFound" : error.status === 409 ? "conflict" : error.status === 400 || error.status === 413 ? "invalidRequest" : "forbidden", error.message);
    if (error instanceof LightspeedApiError) return new Response(JSON.stringify(error.payload), { status: error.status, headers: { "content-type": "application/problem+json" } });
    if (isUniverseHandleViolation(error)) return problem(c, 409, "conflict", universeHandleTakenMessage());
    if ((error as { cause?: { code?: string } }).cause?.code === "23505") return problem(c, 409, "conflict", "resource already exists");
    console.error("Platform API failed", error); return problem(c, 500, "internal", "Platform request failed");
  });
  for (const [operation, spec] of Object.entries(PLATFORM_OPERATIONS)) {
    if (!spec.path.startsWith("/api/v1/platform/")) continue;
    if (operation.startsWith("platform/session/") || operation.startsWith("platform/credentials/") || operation.includes("/credentials/")) continue;
    const path = spec.path.replace(/^\/api\/v1\/platform/, "").replace(/\{([^}]+)\}/g, ":$1");
    app.on(spec.method, path, async c => {
      const auth = getAuth(c);
      let body: Record<string, unknown> = {};
      // A DELETE may carry options such as `dryRun` in a JSON body, or no body;
      // so may a POST whose only input is in its path, such as an apply. Clients
      // leave out an empty body. A PUT or PATCH replaces something and needs one.
      if (spec.method !== "GET") {
        // The operation picks the size limit: a template with inlined files may be larger than other bodies.
        try { body = await policyBody(c.req.raw, { optional: spec.method === "DELETE" || spec.method === "POST", operation }); } catch (error) { if (error instanceof HTTPException) throw error; return problem(c, 400, "invalidRequest", "JSON object required"); }
        if (!body || typeof body !== "object" || Array.isArray(body)) return problem(c, 400, "invalidRequest", "JSON object required");
      }
      const parameters: Record<string, unknown> = { ...body };
      // A read's own parameters, such as a filter, come in the query string.
      if (spec.method === "GET" && "shape" in spec.params) {
        for (const [name, value] of Object.entries(c.req.query())) if (Object.hasOwn(spec.params.shape, name) && !spec.path.includes(`{${name}}`)) parameters[name] = value;
      }
      for (const match of spec.path.matchAll(/\{([^}]+)\}/g)) {
        if (Object.hasOwn(body, match[1]!)) return problem(c, 400, "invalidRequest", "path-owned field must not appear in body");
        parameters[match[1]!] = c.req.param(match[1]!);
      }
      const parsed = spec.params.safeParse(parameters);
      if (!parsed.success) return problem(c, 400, "invalidRequest", parsed.error.issues.map(issue => `${issue.path.join(".")}: ${issue.message}`).join("; "));
      // An app token works inside universes. Outside them it may only find
      // its organizations, not read how they are managed.
      if (auth.credential.kind === "oauthApp" && !spec.path.includes("{universe}") && operation !== "platform/organizations/list") throw new GateRefusal(403, "app tokens reach universes only");
      if (auth.credential.restrictions.universeIds && operation.startsWith("platform/organizations/") && spec.method !== "GET") throw new GateRefusal(403, "universe-restricted credential cannot mutate organization-wide resources");
      enforceRestrictions(auth, { operation, ...(typeof parameters.organizationId === "string" ? { organizationId: parameters.organizationId } : {}), write: spec.method !== "GET" && typeof parameters.universe !== "string", membership: MEMBERSHIP_OPERATIONS.has(operation) });
      return c.json(await dispatch(ctx, auth, operation as PlatformOperationId, parsed.data as Record<string, unknown>));
    });
  }
  return app;
}

/** Deployment-wide state requires a credential with no organization or universe scope. */
function requireDeploymentAuthority(auth: AuthContext, action: "configureDeployment" | "manageVaults" | "manageTemplates" | "managePersonalUniverses" | "provisionCompanyUsers") {
  if (!deploymentAllows(auth, action)) throw new GateRefusal(403, `deployment permission required: ${action}`);
  if (auth.credential.restrictions.organizationIds || auth.credential.restrictions.universeIds) throw new GateRefusal(403, "credential is limited to some organizations or universes");
}

function isUserOperation(operation: PlatformOperationId): operation is keyof typeof USER_OPERATIONS { return Object.hasOwn(USER_OPERATIONS, operation); }

/** The operations `manageMemberships` reaches inside shared organizations. */
const MEMBERSHIP_OPERATIONS: ReadonlySet<string> = new Set([
  "platform/organizations/members/list", "platform/organizations/members/put", "platform/organizations/members/delete",
  "platform/universes/grants/list", "platform/universes/grants/put", "platform/universes/grants/delete",
] satisfies PlatformOperationId[]);

/** Every shared organization's id, handle and name, and nothing else of them:
 * what a deployment workload that manages providers, vaults or templates needs to name
 * the organizations its rules reach, and one that manages memberships needs
 * to name the organizations it synchronizes. Personal organizations, named after
 * their owners, are left out: a rule reaches them by the personalOrganizations
 * scope, not by name, and a workload that manages personal universes gets
 * them from organization access. Any other deployment workload sees none. */
async function organizationDirectory(ctx: AppContext, auth: AuthContext) {
  if (!administersDeployment(auth, "configureDeployment") && !administersDeployment(auth, "manageVaults") && !administersDeployment(auth, "manageTemplates") && !administersDeployment(auth, "manageMemberships")) return { organizations: [], canCreate: false };
  const organizations = await ctx.db.select({ id: schema.organization.id, handle: schema.organization.slug, name: schema.organization.name }).from(schema.organization)
    .where(isNull(schema.organization.personalUserId)).orderBy(schema.organization.slug);
  return { organizations, canCreate: false };
}

async function dispatch(ctx: AppContext, auth: AuthContext, operation: PlatformOperationId, params: Record<string, unknown>): Promise<unknown> {
  const organizationId = params.organizationId as string;
  // Users belong to the deployment; their operations check their own
  // deployment permissions (provisionCompanyUsers, resetCompanyIdentities).
  if (isUserOperation(operation)) return handleUserOperation(ctx, auth, operation, params);
  switch (operation) {
    case "platform/service-users/federated-credentials/list": return listFederatedCredentials(ctx, auth, params as PlatformOperationParams<typeof operation>);
    case "platform/service-users/federated-credentials/put": return putFederatedCredential(ctx, auth, params as PlatformOperationParams<typeof operation>);
    case "platform/service-users/federated-credentials/delete": return deleteFederatedCredential(ctx, auth, params as PlatformOperationParams<typeof operation>);
    case "platform/organizations/apps/put": return putOAuthApp(ctx, auth, params as PlatformOperationParams<"platform/organizations/apps/put">);
    case "platform/organizations/apps/list": return listOAuthApps(ctx, auth, organizationId);
    case "platform/organizations/apps/read": return readOAuthApp(ctx, auth, organizationId, params.clientId as string);
    case "platform/organizations/apps/create": {
      const { organizationId: _, ...input } = params as PlatformOperationParams<"platform/organizations/apps/create">;
      return createOAuthApp(ctx, auth, organizationId, input);
    }
    case "platform/organizations/apps/update": {
      const { organizationId: _, clientId, ...input } = params as PlatformOperationParams<"platform/organizations/apps/update">;
      return updateOAuthApp(ctx, auth, organizationId, clientId, input);
    }
    case "platform/organizations/apps/rotate-secret": return rotateOAuthAppSecret(ctx, auth, organizationId, params.clientId as string);
    case "platform/organizations/apps/delete": return deleteOAuthApp(ctx, auth, organizationId, params.clientId as string);
    case "platform/settings/list": {
      requireDeploymentAuthority(auth, "configureDeployment");
      return { settings: await listPlatformSettings(ctx.db, ctx.env) };
    }
    case "platform/settings/put": {
      requireDeploymentAuthority(auth, "configureDeployment");
      const { key, value } = params as PlatformOperationParams<"platform/settings/put">;
      const setting = await putPlatformSetting(ctx.db, ctx.env, auth.actorId, key, value);
      await auditAsSubject(ctx.db, auth, { action: "platform.setting.put", targetId: key, details: { value: value === null ? null : String(value) } });
      return { setting };
    }
    case "platform/organizations/list": {
      // A deployment workload sees the shared directory its rules name, and
      // the personal organizations it administers in full.
      const directory = auth.principal.kind === "deploymentWorkload" ? (await organizationDirectory(ctx, auth)).organizations : [];
      const accessible = await listOrganizationsForPrincipal(ctx, auth, { includeEnrollment: true });
      const limits = auth.credential.restrictions;
      const canCreate = deploymentAllows(auth, "createOrganization")
        && !limits.readOnly && !limits.organizationIds && !limits.universeIds && (!limits.operations || limits.operations.includes("platform/organizations/create"));
      const [counts, named, settings] = await Promise.all([
        universeCounts(ctx.db, accessible.filter(countsUniverses).map(access => access.organization.id)),
        withOwnerNames(ctx.db, accessible.map(access => access.organization)),
        platformSettings(ctx.db, ctx.env),
      ]);
      return { organizations: [...directory, ...accessible.map((access, index) => ({ ...organizationView(named[index]!, access, counts.get(access.organization.id) ?? 0, settings), enrollment: access.enrollment }))], canCreate };
    }
    case "platform/organizations/ensure-personal": {
      const input = params as PlatformOperationParams<typeof operation>;
      requireDeploymentAuthority(auth, "managePersonalUniverses");
      // Even a preview by email or external ID can reveal a directory entry.
      if (!("userId" in input.personal)) requireDeploymentAuthority(auth, "provisionCompanyUsers");
      return ensurePersonalOrganizationForOwner(ctx, auth, input);
    }
    case "platform/organizations/create": {
      if (!deploymentAllows(auth, "createOrganization")) throw new GateRefusal(403, "deployment permission required: createOrganization");
      // A scoped credential cannot create a resource outside its declared organization set.
      if (auth.credential.restrictions.organizationIds || auth.credential.restrictions.universeIds) throw new GateRefusal(403, "credential cannot create organizations outside its scope");
      const input = params as PlatformOperationParams<"platform/organizations/create">;
      const adminId = input.initialAdminUserId ?? (auth.principal.kind === "user" ? auth.principal.id : undefined);
      if (!adminId) throw new GateRefusal(400, "initial organization admin required");
      const [user] = await ctx.db.select().from(schema.user).where(eq(schema.user.id, adminId)).limit(1);
      if (!user || user.banned) throw new GateRefusal(400, "initial admin must be an active user");
      const organization = await ctx.db.transaction(async tx => {
        const [created] = await tx.insert(schema.organization).values({ id: crypto.randomUUID(), name: input.name, slug: input.handle, createdAt: new Date(), universeQuota: input.universeQuota ?? null, baseUniverseRole: input.baseUniverseRole === undefined ? "viewer" : input.baseUniverseRole, defaultProtected: input.defaultProtected ?? true, requireProtected: input.requireProtected ?? false }).returning();
        await tx.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: created!.id, userId: adminId, role: "admin", createdAt: new Date() });
        await auditAsSubject(tx, auth, { action: "organization.create", targetId: created!.id });
        return created!;
      });
      const access = await organizationForPrincipal(ctx, auth, organization.id);
      if (!access) throw new GateRefusal(403, "created organization is outside this credential's scope");
      return { organization: organizationView(organization, access, 0, await platformSettings(ctx.db, ctx.env)) };
    }
    case "platform/organizations/read": {
      const access = await organizationForPrincipal(ctx, auth, organizationId, { includeEnrollment: true }); if (!access) throw new GateRefusal(404, "organization not found");
      const [named] = await withOwnerNames(ctx.db, [access.organization]);
      return { organization: { ...organizationView(named!, access, countsUniverses(access) ? await universeCount(ctx.db, organizationId) : 0, await platformSettings(ctx.db, ctx.env)), enrollment: access.enrollment } };
    }
    case "platform/organizations/update": {
      const access = await requireOrganizationAction(ctx, auth, organizationId, "managePolicy");
      const { organizationId: _, ...input } = params as PlatformOperationParams<"platform/organizations/update">;
      if (input.universeQuota !== undefined && !deploymentAllows(auth, "setUniverseQuota")) throw new GateRefusal(403, "deployment permission required: setUniverseQuota");
      if (input.name !== undefined) await refusePersonalOrganization(ctx.db, organizationId, "name");
      if (input.membershipPolicy !== undefined) await refusePersonalOrganization(ctx.db, organizationId, "membership policy");
      const organization = await ctx.db.transaction(async tx => {
        const [current] = await tx.select().from(schema.organization).where(eq(schema.organization.id, organizationId)).for("update");
        await requireOrganizationAction({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, organizationId, "managePolicy");
        if (input.requireProtected === true && !current?.requireProtected) {
          const universes = await tx.select().from(schema.universes).where(eq(schema.universes.organizationId, organizationId));
          for (const universe of universes) {
            if (universe.status === "deleting") throw new GateRefusal(409, "wait for universe deletion before requiring protection");
            const state = universe.status === "provisioning" ? universe.runtimeConfiguration : (await deploymentClient(ctx.env).call("deployment/universes/read", { universe: universe.lightspeedUniverseId }, { signal: AbortSignal.timeout(30000) })).universe;
            if (state.protected !== true || state.expiresAtMs != null) throw new GateRefusal(409, "protect every universe and clear expiry before requiring organization protection");
          }
        }
        const [updated] = await tx.update(schema.organization).set(input).where(eq(schema.organization.id, organizationId)).returning();
        await auditAsSubject(tx, auth, { action: "organization.update", targetId: organizationId });
        return updated!;
      });
      const [named] = await withOwnerNames(ctx.db, [organization]);
      return { organization: organizationView(named!, access, await universeCount(ctx.db, organizationId), await platformSettings(ctx.db, ctx.env)) };
    }
    case "platform/organizations/members/list": {
      const organization = await requireMemberDirectory(ctx, auth, organizationId, operation);
      const rows = await ctx.db.select({ user: schema.user, membership: schema.member }).from(schema.user).leftJoin(schema.member, and(eq(schema.member.userId, schema.user.id), eq(schema.member.organizationId, organizationId)));
      const members = rows.flatMap(({ user, membership }) => {
        const manual = ["member", "creator", "admin"].includes(membership?.role ?? "") ? membership!.role as OrganizationRole : undefined;
        const declared = declaredPrincipalRole(organization.organization.membershipPolicy, user, ["member", "creator", "admin"] as const);
        const role = declaredPrincipalRole(organization.organization.membershipPolicy, user, ["member", "creator", "admin"] as const, manual);
        return role ? [{ id: membership?.id ?? `declared:${user.id}`, userId: user.id, name: user.name, email: user.email, role, added: manual !== undefined, declared: declared !== undefined, createdAt: membership?.createdAt ?? user.createdAt }] : [];
      });
      return { members };
    }
    case "platform/organizations/members/put": {
      const authority = await requireMembershipAuthority(ctx, auth, organizationId, operation);
      await refusePersonalOrganization(ctx.db, organizationId, "members");
      const input = params as PlatformOperationParams<"platform/organizations/members/put">;
      const [user] = await ctx.db.select().from(schema.user).where(eq(schema.user.id, input.userId)).limit(1);
      if (!user || user.banned) throw new GateRefusal(404, "active user not found");
      const member = await ctx.db.transaction(async tx => {
        await tx.execute(sql`SELECT id FROM organization WHERE id = ${organizationId} FOR UPDATE`);
        await requireMembershipAuthority({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, organizationId, operation);
        const [current] = await tx.select().from(schema.member).where(and(eq(schema.member.organizationId, organizationId), eq(schema.member.userId, input.userId))).limit(1);
        // Only an Admin who can act keeps the organization administered: an
        // unbound or suspended one added in the same run does not replace them.
        if (current?.role === "admin" && input.role !== "admin" && usableIdentity(user) && !(await usableAdminRemains(tx, organizationId, input.userId))) {
          throw new GateRefusal(409, "organization must retain an explicit admin who is active and bound to a sign-in identity");
        }
        const [updated] = current ? await tx.update(schema.member).set({ role: input.role }).where(eq(schema.member.id, current.id)).returning() : await tx.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: organizationId, userId: input.userId, role: input.role, createdAt: new Date() }).returning();
        await auditAsSubject(tx, auth, { action: "organization.member.put", targetId: input.userId, details: { organizationId, role: input.role ?? "member" } });
        return updated!;
      });
      return { member: { id: member.id, userId: member.userId, role: member.role, added: true, declared: declaredPrincipalRole(authority.organization.membershipPolicy, user, ["member", "creator", "admin"] as const) !== undefined, createdAt: member.createdAt, name: user.name, email: user.email } };
    }
    case "platform/organizations/members/delete": {
      await requireMembershipAuthority(ctx, auth, organizationId, operation);
      await refusePersonalOrganization(ctx.db, organizationId, "members");
      await ctx.db.transaction(async tx => {
        await tx.execute(sql`SELECT id FROM organization WHERE id = ${organizationId} FOR UPDATE`);
        await requireMembershipAuthority({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, organizationId, operation);
        const [current] = await tx.select().from(schema.member).where(and(eq(schema.member.organizationId, organizationId), eq(schema.member.userId, params.userId as string))).limit(1);
        if (current?.role === "admin") {
          const [removed] = await tx.select().from(schema.user).where(eq(schema.user.id, current.userId)).limit(1);
          if ((!removed || usableIdentity(removed)) && !(await usableAdminRemains(tx, organizationId, current.userId))) {
            throw new GateRefusal(409, "organization must retain an explicit admin who is active and bound to a sign-in identity");
          }
        }
        if (current) await tx.delete(schema.member).where(eq(schema.member.id, current.id));
        // Roles given in this organization's universes go with the membership,
        // unless a directory declaration keeps the person a member.
        const [organization] = await tx.select().from(schema.organization).where(eq(schema.organization.id, organizationId)).limit(1);
        const [user] = await tx.select().from(schema.user).where(eq(schema.user.id, params.userId as string)).limit(1);
        const declared = user && declaredPrincipalRole(organization!.membershipPolicy, user, ORGANIZATION_ROLES) !== undefined;
        const removedGrants = declared ? [] : await tx.delete(schema.universeGrants).where(and(eq(schema.universeGrants.userId, params.userId as string),
          inArray(schema.universeGrants.universeId, tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.organizationId, organizationId))))).returning({ id: schema.universeGrants.id });
        await auditAsSubject(tx, auth, { action: "organization.member.delete", targetId: params.userId as string, details: { organizationId, removedUniverseGrants: String(removedGrants.length) } });
      });
      return { ok: true };
    }
    case "platform/organizations/service-users/list": {
      const access = await requireOrganizationDirectory(ctx, auth, organizationId);
      const users = await listDirectoryServiceUsers(ctx, auth, access);
      return { serviceUsers: users.map(({ user, declarations }) => ({ ...serviceUserView(user), federatedCredentials: declarations })) };
    }
    case "platform/organizations/service-users/create": {
      await requireOrganizationAction(ctx, auth, organizationId, "manageServiceUsers");
      const input = params as PlatformOperationParams<"platform/organizations/service-users/create">;
      const [serviceUser] = await ctx.db.insert(schema.serviceUsers).values({ organizationId: organizationId, name: input.name, role: input.role }).returning();
      await auditAsSubject(ctx.db, auth, { action: "serviceUser.create", targetId: serviceUser!.id, details: { organizationId } });
      return { serviceUser: serviceUserView(serviceUser!) };
    }
    case "platform/organizations/service-users/update": {
      await requireOrganizationAction(ctx, auth, organizationId, "manageServiceUsers");
      const { organizationId: _, serviceUserId, ...input } = params as PlatformOperationParams<"platform/organizations/service-users/update">;
      const serviceUser = await ctx.db.transaction(async tx => {
        await tx.select({ id: schema.organization.id }).from(schema.organization).where(eq(schema.organization.id, organizationId)).for("update");
        await requireOrganizationAction({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, organizationId, "manageServiceUsers");
        const [updated] = await tx.update(schema.serviceUsers).set(input).where(and(eq(schema.serviceUsers.organizationId, organizationId), eq(schema.serviceUsers.id, serviceUserId))).returning();
        return updated;
      });
      if (!serviceUser) throw new GateRefusal(404, "service user not found");
      await auditAsSubject(ctx.db, auth, { action: "serviceUser.update", targetId: serviceUser.id, details: { organizationId } });
      return { serviceUser: serviceUserView(serviceUser) };
    }
    case "platform/universes/adopt": return { universe: await adoptManagedUniverse(ctx, auth, organizationId, params as PlatformOperationParams<"platform/universes/adopt">) };
    case "platform/universes/create": return { universe: await createManagedUniverse(ctx, auth, organizationId, params as PlatformOperationParams<"platform/universes/create">) };
    case "platform/universes/read": {
      const access = await universeForPrincipal(ctx, auth, params.universe as string);
      if (!access) throw new GateRefusal(404, "universe not found");
      enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: false });
      return { universe: universeView(access) };
    }
    case "platform/universes/access-policy/read": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      return { policy: access.universe.accessPolicy ?? {} };
    }
    case "platform/universes/update": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      return { universe: await updateUniverseLifecycle(ctx, access, params as PlatformOperationParams<"platform/universes/update">) };
    }
    case "platform/universes/grants/list": {
      const access = await grantScope(ctx, auth, params.universe as string, operation);
      return { grants: await listGrants(ctx, access) };
    }
    case "platform/universes/grants/put": {
      const access = await grantScope(ctx, auth, params.universe as string, operation);
      const input = params as PlatformOperationParams<"platform/universes/grants/put">;
      const target = await requireOrganizationPrincipal(ctx, access.organization.id, input.principal);
      const grant = await ctx.db.transaction(async tx => {
        await tx.execute(sql`SELECT id FROM organization WHERE id = ${access.organization.id} FOR UPDATE`);
        await tx.execute(sql`SELECT id FROM universes WHERE id = ${access.universe.id} FOR UPDATE`);
        await grantScope({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, { platformId: access.universe.id }, operation);
        await requireOrganizationPrincipal({ ...ctx, db: tx as unknown as AppContext["db"] }, access.organization.id, input.principal);
        const where = and(eq(schema.universeGrants.universeId, access.universe.id), input.principal.kind === "user" ? eq(schema.universeGrants.userId, input.principal.id) : eq(schema.universeGrants.serviceUserId, input.principal.id));
        const [current] = await tx.select().from(schema.universeGrants).where(where).limit(1);
        if (current?.role === "owner" && input.role !== "owner") await requireOtherOwner(tx, access, current.id);
        const [updated] = current ? await tx.update(schema.universeGrants).set({ role: input.role }).where(eq(schema.universeGrants.id, current.id)).returning() : await tx.insert(schema.universeGrants).values({ universeId: access.universe.id, role: input.role, ...(input.principal.kind === "user" ? { userId: input.principal.id } : { serviceUserId: input.principal.id }) }).returning();
        await auditAsSubject(tx, auth, { action: "universe.grant.put", targetId: input.principal.id, universeId: access.universe.id, details: { role: input.role } });
        return updated!;
      });
      return { grant: { id: grant.id, universeId: grant.universeId, principal: input.principal, role: grant.role, name: target.name, createdAt: grant.createdAt } };
    }
    case "platform/universes/grants/delete": {
      const access = await grantScope(ctx, auth, params.universe as string, operation);
      await ctx.db.transaction(async tx => {
        await tx.execute(sql`SELECT id FROM organization WHERE id = ${access.organization.id} FOR UPDATE`);
        await tx.execute(sql`SELECT id FROM universes WHERE id = ${access.universe.id} FOR UPDATE`);
        await grantScope({ ...ctx, db: tx as unknown as AppContext["db"] }, auth, { platformId: access.universe.id }, operation);
        const [grant] = await tx.select().from(schema.universeGrants).where(and(eq(schema.universeGrants.universeId, access.universe.id), eq(schema.universeGrants.id, params.grantId as string))).limit(1);
        if (grant?.role === "owner") await requireOtherOwner(tx, access, grant.id);
        if (grant) await tx.delete(schema.universeGrants).where(eq(schema.universeGrants.id, grant.id));
        await auditAsSubject(tx, auth, { action: "universe.grant.delete", targetId: params.grantId as string, universeId: access.universe.id });
      });
      return { ok: true };
    }
    case "platform/universes/access-policy/put": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      const { policy } = params as PlatformOperationParams<"platform/universes/access-policy/put">;
      await ctx.db.update(schema.universes).set({ accessPolicy: policy }).where(eq(schema.universes.id, access.universe.id));
      await auditAsSubject(ctx.db, auth, { action: "universe.access-policy.put", universeId: access.universe.id, targetId: access.universe.lightspeedUniverseId });
      return { policy };
    }
    case "platform/environment-providers/rules/list":
      requireDeploymentAuthority(auth, "configureDeployment");
      return listProviderRules(ctx);
    case "platform/environment-providers/rules/read":
      requireDeploymentAuthority(auth, "configureDeployment");
      return readProviderRules(ctx, params.providerId as string);
    case "platform/environment-providers/rules/put": {
      requireDeploymentAuthority(auth, "configureDeployment");
      const { providerId, rules, dryRun } = params as PlatformOperationParams<typeof operation>;
      return putProviderRules(ctx, auth, providerId, rules, dryRun);
    }
    case "platform/universes/environment-providers/read": {
      const access = await universeForPrincipal(ctx, auth, params.universe as string);
      if (!access) throw new GateRefusal(404, "universe not found");
      enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: false });
      return readUniverseProviders(ctx, access.universe.id);
    }
    case "platform/universes/environment-providers/put": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      const { providerIds, dryRun } = params as PlatformOperationParams<typeof operation>;
      return putUniverseProviders(ctx, auth, access.universe.id, providerIds, dryRun);
    }
    case "platform/vaults/rules/list": {
      requireDeploymentAuthority(auth, "manageVaults");
      return { rules: await listVaultRules(ctx) };
    }
    case "platform/vaults/rules/read": {
      requireDeploymentAuthority(auth, "manageVaults");
      return readVaultRules(ctx, params.vault as string);
    }
    case "platform/vaults/rules/put": {
      requireDeploymentAuthority(auth, "manageVaults");
      const { vault, rules, dryRun } = params as PlatformOperationParams<"platform/vaults/rules/put">;
      return putVaultRules(ctx, auth, vault, rules, dryRun ?? false);
    }
    case "platform/universes/vaults/read": {
      const access = await universeForPrincipal(ctx, auth, params.universe as string);
      if (!access) throw new GateRefusal(404, "universe not found");
      enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: false });
      return { vaults: await readUniverseVaultChoices(ctx, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId)) };
    }
    case "platform/universes/vaults/put": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      const { vaults, dryRun } = params as PlatformOperationParams<"platform/universes/vaults/put">;
      return putUniverseVaultChoices(ctx, auth, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId), vaults, dryRun ?? false);
    }
    case "platform/templates/list": {
      requireDeploymentAuthority(auth, "manageTemplates");
      return { templates: await listTemplates(ctx, (params as PlatformOperationParams<typeof operation>).tag) };
    }
    case "platform/templates/read": {
      // Whoever manages templates (a Platform Admin, or a deployment workload
      // given manageTemplates) sees every link; a member of a universe the
      // template is linked or offered to sees the document and its rules. A
      // deployment workload reaches no universe, so without manageTemplates it
      // is refused rather than told the template does not exist.
      if (auth.principal.kind === "deploymentWorkload") requireDeploymentAuthority(auth, "manageTemplates");
      const admin = administersDeployment(auth, "manageTemplates");
      const universes = admin ? "admin" as const : (await listUniverseAccesses(ctx, auth)).map(access => managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId));
      return readTemplate(ctx, params.template as string, universes);
    }
    case "platform/templates/put": {
      requireDeploymentAuthority(auth, "manageTemplates");
      const { template, content, rules, dryRun, unlink } = params as PlatformOperationParams<typeof operation>;
      return putTemplate(ctx, auth, template, { ...(content ? { content } : {}), ...(rules ? { rules } : {}), dryRun: dryRun ?? false, unlink: unlink ?? false });
    }
    case "platform/templates/delete": {
      requireDeploymentAuthority(auth, "manageTemplates");
      const { template, dryRun, unlink } = params as PlatformOperationParams<typeof operation>;
      return deleteTemplate(ctx, auth, template, { dryRun: dryRun ?? false, unlink: unlink ?? false });
    }
    case "platform/templates/apply": {
      requireDeploymentAuthority(auth, "manageTemplates");
      return applyTemplate(ctx, auth, params.template as string);
    }
    case "platform/universes/templates/read": {
      const access = await universeForPrincipal(ctx, auth, params.universe as string);
      if (!access) throw new GateRefusal(404, "universe not found");
      enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: false });
      return readUniverseTemplates(ctx.db, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId));
    }
    case "platform/universes/templates/put": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      const { templates, dryRun, unlink } = params as PlatformOperationParams<typeof operation>;
      return putUniverseTemplates(ctx, auth, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId), templates, { dryRun: dryRun ?? false, unlink: unlink ?? [] });
    }
    case "platform/universes/templates/apply": {
      const access = await ownerAccess(ctx, auth, params.universe as string, operation);
      const { template } = params as PlatformOperationParams<typeof operation>;
      return applyUniverseTemplates(ctx, auth, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId), template);
    }
    case "platform/universes/document/read": {
      const access = await universeForPrincipal(ctx, auth, params.universe as string);
      if (!access) throw new GateRefusal(404, "universe not found");
      enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: false });
      return readUniverseDocument(ctx.db, managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId));
    }
    case "platform/universes/document/put": {
      const { access, universe, stored } = await documentAccess(ctx, auth, params.universe as string, operation);
      const { content, starter, stage, dryRun } = params as PlatformOperationParams<typeof operation>;
      // The sections it writes, and those it releases or empties.
      requireDocumentActions(access, [content, stored]);
      return putUniverseDocument(ctx, auth, universe, { content, ...(starter !== undefined ? { starter } : {}), ...(stage ? { stage } : {}), dryRun: dryRun ?? false });
    }
    case "platform/universes/document/delete": {
      const { access, universe, stored } = await documentAccess(ctx, auth, params.universe as string, operation);
      const { unlink, dryRun } = params as PlatformOperationParams<typeof operation>;
      if (!stored) throw new GateRefusal(404, `${universe.handle} has no universe document.`);
      requireDocumentActions(access, [stored]);
      return deleteUniverseDocument(ctx, auth, universe, { unlink: unlink ?? false, dryRun: dryRun ?? false });
    }
    default: throw new GateRefusal(404, "unknown Platform operation");
  }
}

/** The universe actions a universe document's section needs, as writing its
 * resources directly does: a credential of the universe's own vault, a model
 * default and an MCP server are configured resources, a profile is managed,
 * and a workspace is created and its files written. */
const DOCUMENT_SECTION_ACTIONS: Readonly<Record<keyof UniverseDocumentContent, readonly UniverseAction[]>> = {
  credentials: ["configureResource"],
  modelDefaults: ["configureResource"],
  mcpServers: ["configureResource"],
  profiles: ["manageProfile"],
  workspaces: ["createWorkspace", "useResource"],
};

/** A universe document write: the universe, admitted as a write on it, and
 * the document it has stored, if any. Neither `manageTemplates` nor
 * `administer` is needed: each section needs its own actions. */
async function documentAccess(ctx: AppContext, auth: AuthContext, reference: string, operation: string) {
  const access = await universeForPrincipal(ctx, auth, reference);
  if (!access) throw new GateRefusal(404, "universe not found");
  enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: true });
  const universe = managedUniverse({ ...access.universe, handle: access.handle }, access.organization.personalUserId);
  return { access, universe, stored: (await readUniverseDocument(ctx.db, universe)).document?.content ?? null };
}

/** Refuses a caller without every action the sections of `documents` need.
 * A document with no section at all still configures the universe. */
function requireDocumentActions(access: UniverseAccess, documents: ReadonlyArray<UniverseDocumentContent | null>) {
  const sections = new Set(documents.flatMap(document => document ? (Object.keys(document) as Array<keyof UniverseDocumentContent>).filter(section => document[section] !== undefined) : []));
  const needed = sections.size ? [...sections].flatMap(section => DOCUMENT_SECTION_ACTIONS[section] ?? []) : ["configureResource" as const];
  const missing = [...new Set(needed)].find(action => !access.actions.has(action));
  if (missing) throw new GateRefusal(403, `universe permission required: ${missing}`);
}

async function ownerAccess(ctx: AppContext, auth: AuthContext, reference: UniverseReference, operation: string) {
  const access = await universeForPrincipal(ctx, auth, reference);
  if (!access) throw new GateRefusal(404, "universe not found");
  enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: !/\/(list|read)$/.test(operation) });
  if (!access.actions.has("administer")) throw new GateRefusal(403, "universe permission required: administer");
  return access;
}
/** The universe whose explicit grants the caller manages: as its Owner
 * (`administer`), or, for a deployment workload holding `manageMemberships`,
 * as a universe of a shared organization, with no universe action. */
async function grantScope(ctx: AppContext, auth: AuthContext, reference: UniverseReference, operation: string): Promise<GrantScope> {
  const deployment = await membershipUniverse(ctx, auth, reference);
  if (!deployment) return ownerAccess(ctx, auth, reference, operation);
  enforceRestrictions(auth, { operation, organizationId: deployment.organization.id, universeId: deployment.universe.lightspeedUniverseId, write: !/\/(list|read)$/.test(operation), membership: true });
  return deployment;
}
/** The organization whose members the caller may list, with the membership
 * policy that declares some of them: through `manageMemberships` at the
 * deployment, or as for any other principal browse. */
async function requireMemberDirectory(ctx: AppContext, auth: AuthContext, organizationId: string, operation: string): Promise<Pick<OrganizationAccess, "organization">> {
  if (auth.principal.kind === "deploymentWorkload" && auth.principal.actions.has("manageMemberships")) {
    const authority = await requireMembershipAuthority(ctx, auth, organizationId, operation, "browse");
    if (authority.deployment) return authority;
  }
  return requireOrganizationDirectory(ctx, auth, organizationId);
}
/** The organization whose principals the caller may browse. */
async function requireOrganizationDirectory(ctx: AppContext, auth: AuthContext, organizationId: string): Promise<OrganizationAccess> {
  const organization = await organizationForPrincipal(ctx, auth, organizationId); if (!organization) throw new GateRefusal(404, "organization not found");
  if (organization.actions.has("manageMembers")) return organization;
  // Choosing whom to grant a universe needs the organization's principals.
  if ((await listUniverseAccesses(ctx, auth)).some(access => access.organization.id === organizationId && access.actions.has("administer"))) return organization;
  throw new GateRefusal(403, "browsing organization principals requires manageMembers, or administer on one of its universes");
}
/** Only an Owner who is still in the organization, and can act, keeps a
 * universe owned: an enabled service user, or a person who is not suspended
 * and is bound to a sign-in identity. An unbound Owner granted in the same
 * run does not replace the last usable one. */
async function requireOtherOwner(db: Pick<AppContext["db"], "select">, access: GrantScope, grantId: string) {
  // Removing an Owner who cannot act takes no authority away.
  const [leaving] = await db.select({ user: schema.user }).from(schema.universeGrants).innerJoin(schema.user, eq(schema.user.id, schema.universeGrants.userId)).where(eq(schema.universeGrants.id, grantId)).limit(1);
  if (leaving && !usableIdentity(leaving.user)) return;
  const others = await db.select().from(schema.universeGrants).where(and(eq(schema.universeGrants.universeId, access.universe.id), eq(schema.universeGrants.role, "owner"), ne(schema.universeGrants.id, grantId)));
  const active = await activeGrantIds(db, access.organization, others);
  const userIds = others.flatMap(grant => grant.userId && active.has(grant.id) ? [grant.userId] : []);
  const usable = new Set((userIds.length ? await db.select().from(schema.user).where(inArray(schema.user.id, userIds)) : []).filter(usableIdentity).map(user => user.id));
  if (!others.some(grant => active.has(grant.id) && (grant.serviceUserId !== null || usable.has(grant.userId!)))) {
    throw new GateRefusal(409, "universe must retain at least one explicit Owner who is an organization member, active and bound to a sign-in identity");
  }
}
async function listGrants(ctx: AppContext, access: GrantScope) {
  const rows = await ctx.db.select({ grant: schema.universeGrants, userName: schema.user.name, serviceUserName: schema.serviceUsers.name }).from(schema.universeGrants)
    .leftJoin(schema.user, eq(schema.user.id, schema.universeGrants.userId)).leftJoin(schema.serviceUsers, eq(schema.serviceUsers.id, schema.universeGrants.serviceUserId)).where(eq(schema.universeGrants.universeId, access.universe.id));
  const active = await activeGrantIds(ctx.db, access.organization, rows.map(row => row.grant));
  return rows.map(({ grant, userName, serviceUserName }) => ({ id: grant.id, universeId: grant.universeId, principal: { kind: grant.userId ? "user" : "serviceUser", id: grant.userId ?? grant.serviceUserId! } as PrincipalRef, role: grant.role, name: userName ?? serviceUserName ?? "Removed principal", active: active.has(grant.id), createdAt: grant.createdAt }));
}
