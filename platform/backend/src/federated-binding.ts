import { and, eq, or } from "drizzle-orm";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import { credentialRestrictionsSchema } from "@lightspeed-ai/platform-shared";
import { auditAsSubject } from "./identity-audit.js";
import { deploymentWorkloadActorId, type AuthContext } from "./auth-context.js";
import type { DeploymentWorkload } from "./federation-config.js";
import type { WorkloadFederation, WorkloadIdentity } from "./federation.js";

/** An unusable binding still owns its subject and must never be eligible for enrollment. */
export async function resolveFederatedBinding(db: Pick<Db, "select" | "insert" | "update">, identity: WorkloadIdentity) {
  const { federatedCredentials, serviceUsers, organization } = schema;
  const [row] = await db.select({ credential: federatedCredentials, serviceUser: serviceUsers, handle: organization.slug })
    .from(federatedCredentials)
    .innerJoin(serviceUsers, eq(serviceUsers.id, federatedCredentials.serviceUserId))
    .innerJoin(organization, eq(organization.id, serviceUsers.organizationId))
    .where(and(eq(federatedCredentials.issuer, identity.issuer), eq(federatedCredentials.subject, identity.subject)));
  if (!row) return null;
  const limits = credentialRestrictionsSchema.safeParse(row.credential.restrictions);
  if (!limits.success || !row.serviceUser.enabled ||
    (row.credential.serviceAccountUid !== null && row.credential.serviceAccountUid !== identity.serviceAccountUid)) {
    return { auth: null };
  }
  const { issuer, subject } = identity;
  const auth: AuthContext = {
    principal: { kind: "serviceUser", id: row.serviceUser.id, serviceUser: row.serviceUser,
      organizationId: row.serviceUser.organizationId, platformAdmin: false },
    credential: { kind: "federated", id: row.credential.id, restrictions: limits.data, workload: { issuer, subject } },
    actorId: `serviceUser:${row.serviceUser.id}`,
  };
  await db.update(federatedCredentials).set({ lastUsedAt: new Date() }).where(eq(federatedCredentials.id, row.credential.id));
  await auditAsSubject(db, auth, { action: "serviceUser.authenticate", targetId: row.serviceUser.id });
  return { auth, handle: row.handle, organizationId: row.serviceUser.organizationId };
}

/** A verified token for a subject the federation file declares as a
 * deployment workload authenticates as that workload, or not at all: a
 * ServiceAccount UID other than the declared one is refused rather than
 * falling back to a stored binding. Each authentication is audited, as a
 * service user's is. */
export async function resolveDeploymentWorkload(db: Pick<Db, "insert">, workload: DeploymentWorkload, identity: WorkloadIdentity): Promise<AuthContext | null> {
  if (workload.serviceAccountUid !== undefined && workload.serviceAccountUid !== identity.serviceAccountUid) return null;
  const { issuer, subject } = identity;
  const auth: AuthContext = {
    principal: { kind: "deploymentWorkload", name: workload.name, actions: new Set(workload.actions), workload: { issuer, subject }, platformAdmin: false },
    credential: { kind: "federated", id: workload.name, restrictions: {}, workload: { issuer, subject } },
    actorId: deploymentWorkloadActorId(workload.name),
  };
  await auditAsSubject(db, auth, { action: "deploymentWorkload.authenticate", targetId: workload.name, details: { name: workload.name } });
  return auth;
}

/** Names, once at startup, the stored bindings a deployment workload
 * declaration overrides: they no longer authenticate, since the declared
 * workload is matched first. */
export async function reportShadowedBindings(db: Pick<Db, "select">, federation: WorkloadFederation | undefined, log: (message: string) => void = console.warn): Promise<number> {
  if (!federation?.config.deploymentWorkloads.length) return 0;
  const identifiers = new Map(federation.config.issuers.map(issuer => [issuer.name, issuer.issuer]));
  const { federatedCredentials } = schema;
  const rows = await db.select({ id: federatedCredentials.id, issuer: federatedCredentials.issuer, subject: federatedCredentials.subject, serviceUserId: federatedCredentials.serviceUserId })
    .from(federatedCredentials)
    .where(or(...federation.config.deploymentWorkloads.map(workload =>
      and(eq(federatedCredentials.issuer, identifiers.get(workload.issuer)!), eq(federatedCredentials.subject, workload.subject)))));
  for (const row of rows) {
    const workload = federation.declaredWorkload(row);
    log(`[federation] The federated credential ${row.id} of service user ${row.serviceUserId} binds ${row.subject}, which deployment workload ${workload?.name} declares; the binding is ignored. Delete it, or remove the declaration.`);
  }
  return rows.length;
}
