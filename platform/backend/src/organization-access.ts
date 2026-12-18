import { and, eq, getTableColumns, inArray, isNotNull, isNull, ne, or } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { ORGANIZATION_ROLES, highestRole, organizationActions, organizationRoleSchema, type OrganizationAction, type OrganizationRole, type PersonReference, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { deploymentAllows, enforceRestrictions, type AuthContext } from "./auth-context.js";
import type { AppContext } from "./context.js";
import { HTTPException } from "hono/http-exception";

type Identity = typeof schema.user.$inferSelect;
type Policy<Role extends string> = { members?: (PersonReference & { role: Role })[]; directoryGroupMappings?: { issuer: string; group: string; role: Role }[] };

/** Compare a reference with a stored identity. Provisioning can find a
 * pending user before admission. Only the role check below grants access. */
export function matchesPerson(reference: PersonReference, identity: Identity): boolean {
  // The API rejects mixed references. Also fail closed for malformed stored policies.
  if (Number("email" in reference) + Number("userId" in reference) + Number("externalId" in reference) +
      Number("issuer" in reference || "subject" in reference) !== 1) return false;
  if ("email" in reference) return identity.emailVerified && reference.email.toLowerCase() === identity.email.toLowerCase();
  if ("userId" in reference) return reference.userId === identity.id;
  if (identity.identitySource !== "company") return false;
  if ("externalId" in reference) return !!reference.externalId && reference.externalId === identity.externalId;
  return !!reference.issuer && !!reference.subject && reference.issuer === identity.oidcIssuer && reference.subject === identity.oidcSubject;
}

/** Directory declarations participate in the same scoped role order as manual grants. */
export function declaredPrincipalRole<Role extends string>(policy: Policy<Role> | undefined, identity: Identity, roles: readonly Role[], manual?: Role): Role | undefined {
  if (identity.banned) return undefined;
  let role = manual;
  const grant = (candidate: Role) => { if (roles.includes(candidate) && (role === undefined || roles.indexOf(candidate) > roles.indexOf(role))) role = candidate; };
  const company = identity.identitySource === "company" && identity.companyAdmitted;
  for (const entry of policy?.members ?? []) {
    if (!("email" in entry) && identity.identitySource === "company" && !company) continue;
    if (matchesPerson(entry, identity)) grant(entry.role);
  }
  for (const mapping of policy?.directoryGroupMappings ?? []) if (company && mapping.issuer === identity.oidcIssuer && identity.directoryGroups.includes(mapping.group)) grant(mapping.role);
  return role;
}

/** Whether the credential may reach a resource inside this organization at all.
 * A deployment workload reaches none, unless it manages personal universes;
 * organization access then admits it to personal organizations only. */
export function resourceScopeAllowed(auth: AuthContext, organizationId: string, universeId?: string): boolean {
  const limits = auth.credential.restrictions;
  return (auth.principal.kind !== "deploymentWorkload" || auth.principal.actions.has("managePersonalUniverses"))
    && !(auth.principal.kind === "serviceUser" && auth.principal.organizationId !== organizationId)
    && (!limits.organizationIds || limits.organizationIds.includes(organizationId))
    && (!universeId || !limits.universeIds || limits.universeIds.includes(universeId));
}

type Enrollment = Pick<typeof schema.organizationEnrollments.$inferSelect, "issuer" | "subject" | "subjectPattern">;

type OrganizationRow = typeof schema.organization.$inferSelect & { enrollment?: Enrollment | null };

function selectOrganizations(ctx: AppContext, auth: AuthContext, includeEnrollment: boolean) {
  const { organization, organizationEnrollments } = schema;
  if (includeEnrollment && auth.principal.platformAdmin) {
    const { issuer, subject, subjectPattern } = organizationEnrollments;
    return ctx.db.select({ ...getTableColumns(organization), enrollment: { issuer, subject, subjectPattern } }).from(organization)
      .leftJoin(organizationEnrollments, eq(organizationEnrollments.organizationId, organization.id));
  }
  return ctx.db.select().from(organization);
}

export interface OrganizationAccess {
  enrollment?: Enrollment;
  organization: typeof schema.organization.$inferSelect;
  /** The highest role held, for display. Decisions use `actions`. */
  role: OrganizationRole;
  actions: ReadonlySet<OrganizationAction>;
  /** Whether the principal holds a role here itself, rather than only
   * through deployment administration. Only a member can be granted
   * universe roles or receive the organization's base universe role. */
  member: boolean;
  /** The role the principal holds here itself, if any. */
  held?: OrganizationRole;
}

/** A principal's organization authority: the union of the role it holds
 * there and, for a deployment administrator, the Admin bundle: in every
 * organization, or in personal ones for whoever manages personal universes. */
function organizationAccess(auth: AuthContext, { enrollment, ...organization }: OrganizationRow, held: OrganizationRole | undefined): OrganizationAccess | null {
  const roles: OrganizationRole[] = held ? [held] : [];
  if (deploymentAllows(auth, "administerOrganizations") || (organization.personalUserId && deploymentAllows(auth, "managePersonalUniverses"))) roles.push("admin");
  const role = highestRole(ORGANIZATION_ROLES, roles);
  return role ? { organization, enrollment: enrollment ?? undefined, role, actions: organizationActions(roles), member: held !== undefined, held } : null;
}

export async function organizationForPrincipal(ctx: AppContext, auth: AuthContext, organizationId: string, { includeEnrollment = false } = {}): Promise<OrganizationAccess | null> {
  if (!resourceScopeAllowed(auth, organizationId)) return null;
  if (auth.credential.restrictions.universeIds) {
    if (!auth.credential.restrictions.universeIds.length) return null;
    const [scoped] = await ctx.db.select({ id: schema.universes.id }).from(schema.universes).where(and(eq(schema.universes.organizationId, organizationId), inArray(schema.universes.lightspeedUniverseId, auth.credential.restrictions.universeIds))).limit(1);
    if (!scoped) return null;
  }
  const [organization] = await selectOrganizations(ctx, auth, includeEnrollment).where(eq(schema.organization.id, organizationId)).limit(1);
  if (!organization) return null;
  // A deployment workload holds no role of its own anywhere.
  if (auth.principal.kind === "deploymentWorkload") return organizationAccess(auth, organization, undefined);
  if (auth.principal.kind === "serviceUser") {
    const [serviceUser] = await ctx.db.select().from(schema.serviceUsers).where(and(eq(schema.serviceUsers.id, auth.principal.id), eq(schema.serviceUsers.organizationId, organizationId))).limit(1);
    return organizationAccess(auth, organization, serviceUser?.enabled ? serviceUser.role : undefined);
  }
  const [membership] = await ctx.db.select().from(schema.member).where(and(eq(schema.member.organizationId, organizationId), eq(schema.member.userId, auth.principal.id))).limit(1);
  const manual = organizationRoleSchema.safeParse(membership?.role).data;
  return organizationAccess(auth, organization, declaredPrincipalRole(organization.membershipPolicy, auth.principal.user, ORGANIZATION_ROLES, manual));
}

/** The principal's organization access, refused unless it holds `action` there. */
export async function requireOrganizationAction(ctx: AppContext, auth: AuthContext, organizationId: string, action: OrganizationAction): Promise<OrganizationAccess> {
  const access = await organizationForPrincipal(ctx, auth, organizationId);
  if (!access) throw new HTTPException(404, { message: "organization not found" });
  if (!access.actions.has(action)) throw new HTTPException(403, { message: `organization permission required: ${action}` });
  return access;
}

export function declaredUniverseRole(policy: Policy<UniverseRole>, identity: Identity, manual?: UniverseRole) {
  return declaredPrincipalRole(policy, identity, ["viewer", "contributor", "operator", "owner"] as const, manual);
}

/** A personal organization is presented under its owner's current name, so
 * renaming the user renames it; its stored name is only the creation-time value. */
export async function withOwnerNames<T extends typeof schema.organization.$inferSelect>(db: AppContext["db"], organizations: T[]): Promise<T[]> {
  const owners = [...new Set(organizations.flatMap(organization => organization.personalUserId ? [organization.personalUserId] : []))];
  if (!owners.length) return organizations;
  const names = new Map((await db.select({ id: schema.user.id, name: schema.user.name }).from(schema.user).where(inArray(schema.user.id, owners))).map(user => [user.id, user.name]));
  return organizations.map(organization => {
    const owner = organization.personalUserId ? names.get(organization.personalUserId) : undefined;
    return owner ? { ...organization, name: owner } : organization;
  });
}

/** A personal organization belongs to one user: its membership, membership
 * policy and name are fixed. Its owner may still create service users. */
export async function refusePersonalOrganization(db: AppContext["db"], organizationId: string, change: string) {
  const [organization] = await db.select({ personalUserId: schema.organization.personalUserId }).from(schema.organization).where(eq(schema.organization.id, organizationId)).limit(1);
  if (organization?.personalUserId) throw new HTTPException(409, { message: `a personal organization cannot change its ${change}` });
}

/** Resolve organization inventory with a bounded query count, including declarations.
 * Directory policies are evaluated locally; no query is issued per organization. */
export async function listOrganizationsForPrincipal(ctx: AppContext, auth: AuthContext, { includeEnrollment = false } = {}): Promise<OrganizationAccess[]> {
  // A deployment workload holds no organization membership; it reaches
  // personal organizations only, and only if it manages personal universes.
  const principal = auth.principal;
  if (principal.kind === "deploymentWorkload" && !principal.actions.has("managePersonalUniverses")) return [];
  const organizations = principal.kind === "deploymentWorkload"
    ? await ctx.db.select().from(schema.organization).where(isNotNull(schema.organization.personalUserId))
    : await selectOrganizations(ctx, auth, includeEnrollment);
  const memberships = auth.principal.kind === "user"
    ? await ctx.db.select().from(schema.member).where(eq(schema.member.userId, auth.principal.id)) : [];
  const membershipRoles = new Map(memberships.map(member => [member.organizationId, organizationRoleSchema.safeParse(member.role).data]));
  const serviceUser = auth.principal.kind === "serviceUser" ? (await ctx.db.select().from(schema.serviceUsers).where(eq(schema.serviceUsers.id, auth.principal.id)).limit(1))[0] : null;
  const limitedUniverses = auth.credential.restrictions.universeIds;
  const scopedOrganizations = limitedUniverses ? new Set((limitedUniverses.length ? await ctx.db.select({ organizationId: schema.universes.organizationId }).from(schema.universes).where(inArray(schema.universes.lightspeedUniverseId, limitedUniverses)) : []).map(universe => universe.organizationId)) : null;
  return organizations.flatMap(organization => {
    if (!resourceScopeAllowed(auth, organization.id) || (scopedOrganizations && !scopedOrganizations.has(organization.id))) return [];
    const held = principal.kind === "deploymentWorkload" ? undefined
      : principal.kind === "serviceUser"
        ? (serviceUser?.enabled && serviceUser.organizationId === organization.id ? serviceUser.role : undefined)
        : declaredPrincipalRole(organization.membershipPolicy, principal.user, ORGANIZATION_ROLES, membershipRoles.get(organization.id));
    const access = organizationAccess(auth, organization, held);
    return access ? [access] : [];
  });
}

/** Whether a person can act at all: not suspended and, for a company user,
 * bound to the issuer and subject they sign in with. A user provisioned
 * ahead of sign-in is unbound until then, and so is one whose identity was
 * reset: neither can sign in yet, so neither keeps an organization or a
 * universe administered. */
export function usableIdentity(user: Pick<Identity, "banned" | "identitySource" | "oidcSubject">): boolean {
  return !user.banned && !(user.identitySource === "company" && user.oidcSubject === null);
}

/** The SQL form of `usableIdentity`, over the `user` table. */
export const usableIdentityCondition = () => and(
  or(isNull(schema.user.banned), eq(schema.user.banned, false)),
  or(ne(schema.user.identitySource, "company"), isNotNull(schema.user.oidcSubject)),
);

/** Whether another person than `excludingUserId` holds the explicit Admin
 * role in the organization and can act: an unbound or suspended Admin does
 * not keep the organization administered. Run it inside the transaction that
 * locks the organization row. */
export async function usableAdminRemains(db: Pick<AppContext["db"], "select">, organizationId: string, excludingUserId: string): Promise<boolean> {
  const [other] = await db.select({ id: schema.member.id }).from(schema.member)
    .innerJoin(schema.user, eq(schema.user.id, schema.member.userId))
    .where(and(eq(schema.member.organizationId, organizationId), eq(schema.member.role, "admin"), ne(schema.member.userId, excludingUserId), usableIdentityCondition()))
    .limit(1);
  return other !== undefined;
}

/** Whether the deployment-level membership authority reaches the
 * organization: a deployment workload holding `manageMemberships`, in a
 * shared organization its credential is not narrowed away from. It holds no
 * organization role there, so this admits membership operations only. */
export function administersMemberships(auth: AuthContext, organization: Pick<typeof schema.organization.$inferSelect, "id" | "personalUserId">): boolean {
  const limits = auth.credential.restrictions;
  return auth.principal.kind === "deploymentWorkload" && auth.principal.actions.has("manageMemberships")
    && organization.personalUserId === null && !limits.universeIds
    && (!limits.organizationIds || limits.organizationIds.includes(organization.id));
}

/** The organization whose members the caller manages: through its own
 * `manageMembers`, or through `manageMemberships` at the deployment. A
 * personal organization, which the deployment authority does not reach, is
 * not found. Pass the transaction to recheck under the organization lock. */
export async function requireMembershipAuthority(ctx: AppContext, auth: AuthContext, organizationId: string, operation: string, action: "manageMembers" | "browse" = "manageMembers"): Promise<{ organization: typeof schema.organization.$inferSelect; deployment: boolean; access: OrganizationAccess | null }> {
  if (auth.principal.kind === "deploymentWorkload" && auth.principal.actions.has("manageMemberships")) {
    const [organization] = await ctx.db.select().from(schema.organization).where(eq(schema.organization.id, organizationId)).limit(1);
    if (organization && administersMemberships(auth, organization)) {
      enforceRestrictions(auth, { operation, organizationId, membership: true, write: action === "manageMembers" });
      return { organization, deployment: true, access: null };
    }
    // A workload that also manages personal universes administers those itself.
    if (!auth.principal.actions.has("managePersonalUniverses")) throw new HTTPException(404, { message: "organization not found" });
  }
  if (action === "browse") {
    const access = await organizationForPrincipal(ctx, auth, organizationId);
    if (!access) throw new HTTPException(404, { message: "organization not found" });
    return { organization: access.organization, deployment: false, access };
  }
  const access = await requireOrganizationAction(ctx, auth, organizationId, "manageMembers");
  return { organization: access.organization, deployment: false, access };
}
