import { schema, type Db } from "@lightspeed-ai/platform-db";
import { and, eq } from "drizzle-orm";
import type { UniverseAccess } from "./routes/universes.js";
import { auditAsSubject } from "./identity-audit.js";

// Closing the workload ends its publication, not an independent OAuth grant.
// Gateway admission also requires an open runtime target, even if closure
// happened outside Platform or the registry cleanup has not committed yet.
export async function retireEnvironmentPublication(db: Db, access: UniverseAccess, environmentId: string) {
  const universeId = access.universe.lightspeedUniverseId;
  const { applications, applicationEndpoints, oauthApps, ingressGrants } = schema;
  await db.transaction(async tx => {
    const [publication] = await tx.select({ id: applications.id, endpointId: applicationEndpoints.id })
      .from(applications).innerJoin(applicationEndpoints, eq(applications.id, applicationEndpoints.applicationId))
      .where(and(eq(applications.universeId, universeId), eq(applicationEndpoints.universeId, universeId),
        eq(applicationEndpoints.environmentId, environmentId))).for("update", { of: applications });
    if (!publication) return;
    const [removed] = await tx.delete(applicationEndpoints).where(eq(applicationEndpoints.id, publication.endpointId)).returning();
    if (!removed) return;
    await tx.delete(ingressGrants).where(eq(ingressGrants.applicationId, publication.id));
    const [oauth] = await tx.select({ clientId: oauthApps.clientId }).from(oauthApps).where(eq(oauthApps.applicationId, publication.id));
    if (!oauth) await tx.delete(applications).where(eq(applications.id, publication.id));
    await auditAsSubject(tx, access.auth, { action: "app.unpublish", targetId: publication.id, universeId: access.universe.id,
      details: { reason: "environmentClosed", environmentId } });
  });
}
