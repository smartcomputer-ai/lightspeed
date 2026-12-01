import { and, eq, inArray } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { ORGANIZATION_ROLES, organizationActions, organizationRoleSchema } from "@lightspeed-ai/platform-shared";
import type { AppContext } from "./context.js";
import { hasPlatformAdminRole } from "./context.js";
import { declaredPrincipalRole, declaredUniverseRole } from "./organization-access.js";
import type { UniverseAccess } from "./routes/universes.js";

/** One lookup names at most this many actors: a transcript page's authors. */
export const PEOPLE_LOOKUP_LIMIT = 100;

const SERVICE_USER_ACTOR = "serviceUser:";
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

export interface UniversePerson {
  /** The actor ID the runtime records: a user ID, or `serviceUser:<id>`. */
  id: string;
  name: string;
  kind: "user" | "serviceUser";
}

/** Names the actors among `ids` that hold or held a role in this universe,
 * and the caller. Anyone else is left out rather than refused, so a lookup
 * can neither browse the directory nor tell an unrelated person from an
 * unknown ID. Only names are returned, never email addresses.
 *
 * A person is named while they reach the universe now (an explicit grant,
 * its declared access policy, the organization's base role or universe
 * administration, or platform administration). A grant also names a person
 * who has since left the organization: grants outlive membership, and their
 * messages stay in the transcript. A service user is named when it belongs
 * to the universe's organization and holds a grant here or administers its
 * universes.
 */
export async function universePeople(ctx: Pick<AppContext, "db">, access: UniverseAccess, ids: readonly string[]): Promise<UniversePerson[]> {
  const { universe, organization, auth } = access;
  const userIds = ids.filter(id => !id.startsWith(SERVICE_USER_ACTOR));
  const serviceUserIds = ids.flatMap(id => id.startsWith(SERVICE_USER_ACTOR) && UUID.test(id.slice(SERVICE_USER_ACTOR.length)) ? [id.slice(SERVICE_USER_ACTOR.length)] : []);
  const [users, members, serviceUsers, grants] = await Promise.all([
    userIds.length ? ctx.db.select().from(schema.user).where(inArray(schema.user.id, userIds)) : [],
    userIds.length ? ctx.db.select({ userId: schema.member.userId, role: schema.member.role }).from(schema.member)
      .where(and(eq(schema.member.organizationId, organization.id), inArray(schema.member.userId, userIds))) : [],
    serviceUserIds.length ? ctx.db.select().from(schema.serviceUsers)
      .where(and(eq(schema.serviceUsers.organizationId, organization.id), inArray(schema.serviceUsers.id, serviceUserIds))) : [],
    userIds.length || serviceUserIds.length ? ctx.db.select({ userId: schema.universeGrants.userId, serviceUserId: schema.universeGrants.serviceUserId })
      .from(schema.universeGrants).where(eq(schema.universeGrants.universeId, universe.id)) : [],
  ]);
  const granted = new Set(grants.flatMap(grant => grant.userId ? [grant.userId] : grant.serviceUserId ? [`${SERVICE_USER_ACTOR}${grant.serviceUserId}`] : []));
  const manual = new Map(members.map(member => [member.userId, organizationRoleSchema.safeParse(member.role).data]));
  const people: UniversePerson[] = [];
  for (const user of users) {
    const organizationRole = declaredPrincipalRole(organization.membershipPolicy, user, ORGANIZATION_ROLES, manual.get(user.id));
    const named = user.id === auth.actorId || granted.has(user.id) || hasPlatformAdminRole(user)
      || declaredUniverseRole(universe.accessPolicy, user) !== undefined
      || (organizationRole !== undefined && (organization.baseUniverseRole != null || organizationActions([organizationRole]).has("administerUniverses")));
    if (named) people.push({ id: user.id, name: user.name, kind: "user" });
  }
  for (const serviceUser of serviceUsers) {
    const id = `${SERVICE_USER_ACTOR}${serviceUser.id}`;
    const role = organizationRoleSchema.safeParse(serviceUser.role).data;
    const named = id === auth.actorId || granted.has(id) || (role !== undefined && organizationActions([role]).has("administerUniverses"));
    if (named) people.push({ id, name: serviceUser.name, kind: "serviceUser" });
  }
  return people;
}
