import { HTTPException } from "hono/http-exception";
import type { Context } from "hono";
import type { schema } from "@lightspeed-ai/platform-db";
import type { CredentialRestrictions } from "@lightspeed-ai/platform-db/schema";
import type { ApiVariables } from "./context.js";
import { DEPLOYMENT_ACTIONS, deploymentActions, type DeploymentAction, type PrincipalRef } from "@lightspeed-ai/platform-shared";

export type { CredentialRestrictions };
export type Principal = {
  kind: "user";
  id: string;
  user: typeof schema.user.$inferSelect;
  platformAdmin: boolean;
} | {
  kind: "serviceUser";
  id: string;
  serviceUser: typeof schema.serviceUsers.$inferSelect;
  organizationId: string;
  platformAdmin: false;
} | {
  /** A pipeline the federation file declares. It holds exactly `actions`
   * and nothing else: no organization membership, never Platform Admin, and
   * no organization or universe access except the Admin role in personal
   * organizations that `managePersonalUniverses` gives. It has no database
   * row, so it has no `id` to look up. */
  kind: "deploymentWorkload";
  name: string;
  actions: ReadonlySet<DeploymentAction>;
  /** The issuer identifier (URL) and subject of the token it authenticated with. */
  workload: { issuer: string; subject: string };
  platformAdmin: false;
};

export interface AuthContext {
  principal: Principal;
  credential: {
    /** `oauthApp`: a token an organization app obtained for the signed-in person; `id` is the app's client id. */
    kind: "session" | "cliSession" | "personalKey" | "serviceUserKey" | "federated" | "oauthApp";
    id: string;
    restrictions: CredentialRestrictions;
    workload?: { issuer: string; subject: string };
  };
  actorId: string;
  session?: { id: string; createdAt: Date; expiresAt: Date };
}

export class AuthorizationRefusal extends HTTPException {
  constructor(status: 401 | 403, message: string) { super(status, { message }); }
}

export function getAuth(c: Context<{ Variables: ApiVariables }>): AuthContext {
  const auth = c.get("auth");
  if (!auth) throw new AuthorizationRefusal(401, "Authentication required");
  return auth;
}

/** Credential ceilings always intersect current principal authority, including administrators. */
export function enforceRestrictions(auth: AuthContext, target: {
  operation: string; organizationId?: string; universeId?: string; write?: boolean; createUniverse?: boolean;
  /** A membership operation: organization members or universe grants. A
   * deployment workload holding `manageMemberships` may take it inside a
   * shared organization; which organizations, membership authority decides. */
  membership?: boolean;
}): void {
  const limits = auth.credential.restrictions;
  if (limits.operations && !limits.operations.includes(target.operation)) {
    throw new AuthorizationRefusal(403, "Credential does not permit this operation");
  }
  // A deployment workload holds deployment permissions only: nothing inside an
  // organization or universe, unless it manages personal universes, or the
  // operation is a membership one and it manages memberships. Which
  // organizations those are, organization access decides.
  if (auth.principal.kind === "deploymentWorkload" && !auth.principal.actions.has("managePersonalUniverses")
    && !(target.membership && !target.createUniverse && auth.principal.actions.has("manageMemberships"))
    && (target.organizationId || target.universeId || target.createUniverse)) {
    throw new AuthorizationRefusal(403, "A deployment workload has no organization or universe access");
  }
  if (target.write && limits.universeIds && !target.universeId) throw new AuthorizationRefusal(403, "Universe-limited credentials cannot perform organization-wide operations");
  // An app acts inside universes only: it never manages its organization,
  // even when it reaches every universe there.
  if (target.write && auth.credential.kind === "oauthApp" && !target.universeId) throw new AuthorizationRefusal(403, "App tokens cannot perform organization-wide operations");
  if (target.write && limits.readOnly) throw new AuthorizationRefusal(403, "Credential is read-only");
  if (target.organizationId && ((limits.organizationIds && !limits.organizationIds.includes(target.organizationId)) ||
      (auth.principal.kind === "serviceUser" && auth.principal.organizationId !== target.organizationId))) {
    throw new AuthorizationRefusal(403, "Credential does not permit this organization");
  }
  if (target.universeId && limits.universeIds && !limits.universeIds.includes(target.universeId)) {
    throw new AuthorizationRefusal(403, "Credential does not permit this universe");
  }
  if (target.createUniverse && (limits.allowUniverseCreation === false || limits.universeIds !== undefined)) {
    throw new AuthorizationRefusal(403, "Credential does not permit universe creation");
  }
}

/** Restriction-bearing credentials cannot create, retarget, or widen credentials. */
export function requireCredentialManagement(auth: AuthContext): void {
  if (auth.principal.kind !== "user" || !["session", "cliSession"].includes(auth.credential.kind)) {
    throw new AuthorizationRefusal(403, "Manage credentials from an authenticated human session");
  }
}

/** The person managing keys from a human session: refused for anyone else. */
export function credentialManagerId(auth: AuthContext): string {
  requireCredentialManagement(auth);
  if (auth.principal.kind !== "user") throw new AuthorizationRefusal(403, "Manage credentials from an authenticated human session");
  return auth.principal.id;
}

/** The deployment actions the principal holds, in `DEPLOYMENT_ACTIONS` order:
 * every one for a Platform Admin, the file's list for a deployment workload,
 * none otherwise. Credential restrictions are enforced separately. */
export function principalDeploymentActions(principal: Principal): DeploymentAction[] {
  const held = principal.kind === "deploymentWorkload" ? principal.actions : deploymentActions(principal.platformAdmin);
  return DEPLOYMENT_ACTIONS.filter(action => held.has(action));
}

/** Whether the principal holds a deployment action. Credential restrictions are enforced separately. */
export function deploymentAllows(auth: AuthContext, action: DeploymentAction): boolean {
  const principal = auth.principal;
  if (principal.kind === "deploymentWorkload") return principal.actions.has(action);
  return deploymentActions(principal.platformAdmin).has(action);
}

/** Deployment state, such as shared vaults, templates and settings: the
 * principal holds `action` and its credential is not narrowed to some
 * organizations or universes. */
export function administersDeployment(auth: AuthContext, action: DeploymentAction): boolean {
  return deploymentAllows(auth, action) && !auth.credential.restrictions.organizationIds && !auth.credential.restrictions.universeIds;
}

/** The principal as it can hold a grant or own a universe; a deployment workload never can. */
export function principalRef(principal: Principal): PrincipalRef | null {
  return principal.kind === "deploymentWorkload" ? null : { kind: principal.kind, id: principal.id };
}

/** Who the principal is, as the session and discovery views report it. A
 * deployment workload is known by its name. */
export function principalIdentity(principal: Principal): { kind: Principal["kind"]; id: string; name: string; email: string | null } {
  switch (principal.kind) {
    case "user": return { kind: "user", id: principal.id, name: principal.user.name, email: principal.user.email };
    case "serviceUser": return { kind: "serviceUser", id: principal.id, name: principal.serviceUser.name, email: null };
    case "deploymentWorkload": return { kind: "deploymentWorkload", id: principal.name, name: principal.name, email: null };
  }
}

/** The prefix of a deployment workload's actor id, written with everything it causes. */
export const DEPLOYMENT_WORKLOAD_ACTOR = "deploymentWorkload:";
export function deploymentWorkloadActorId(name: string) { return `${DEPLOYMENT_WORKLOAD_ACTOR}${name}`; }
