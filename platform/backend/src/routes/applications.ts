import { randomUUID } from "node:crypto";
import { and, eq, isNotNull, isNull } from "drizzle-orm";
import { Hono, type Context } from "hono";
import { HTTPException } from "hono/http-exception";
import { z } from "zod";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import { applicationPublicationSchema, type ApplicationList, type ApplicationPublication, type ApplicationView } from "@lightspeed-ai/platform-shared";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import { approvedService } from "../application-services.js";
import { getAuth } from "../auth-context.js";
import type { ApiVariables, AppContext } from "../context.js";
import { parseBody } from "../http.js";
import { auditAsSubject } from "../identity-audit.js";
import { organizationForPrincipal } from "../organization-access.js";
import { GateRefusal, universeClient } from "../runtime-client.js";
import { universeForRequest, type UniverseAccess } from "./universes.js";

const { applications, applicationEndpoints: endpoints, oauthApps } = schema;
type Application = typeof applications.$inferSelect;
type Endpoint = typeof endpoints.$inferSelect;
type ApiContext = Context<{ Variables: ApiVariables }>;
type Scope = {
  organizationId: string;
  universeId: string | null;
  universe: UniverseAccess | null;
  admin: boolean;
  canConfigure: boolean;
};

async function scopeFor(ctx: AppContext, c: ApiContext): Promise<Scope> {
  const id = c.req.param("id");
  if (id !== undefined) {
    const access = await universeForRequest(ctx, c, id);
    if (!access) throw new GateRefusal(404, "universe not found");
    // Listings follow the same read policy as the environment URL. Visiting
    // a private application is a separate gateway decision (useResource).
    if (!access.actions.has("read")) {
      throw new GateRefusal(403, "universe permission required: read");
    }
    return {
      organizationId: access.universe.organizationId, universeId: access.universe.lightspeedUniverseId,
      universe: access, admin: access.organizationActions.has("manageServiceUsers"),
      canConfigure: access.actions.has("configureResource"),
    };
  }
  const organizationId = c.req.param("orgId")!;
  const access = await organizationForPrincipal(ctx, getAuth(c), organizationId);
  if (!access) throw new GateRefusal(404, "organization not found");
  const admin = access.actions.has("manageServiceUsers");
  return { organizationId, universeId: null, universe: null, admin, canConfigure: admin };
}

function inScope(scope: Scope) {
  return and(eq(applications.organizationId, scope.organizationId),
    scope.universeId === null ? isNull(applications.universeId) : eq(applications.universeId, scope.universeId));
}

function view(app: Application, endpoint: Endpoint | null, clientId: string | null, scope: Scope): ApplicationView {
  const { id, organizationId, universeId, name, enabled } = app;
  return {
    id, organizationId, universeId, name, enabled, clientId,
    canManage: scope.canConfigure && (clientId === null || scope.admin),
    endpoint: endpoint && {
      origin: endpoint.origin, access: endpoint.access,
      target: endpoint.environmentId !== null
        ? { kind: "environment", environmentId: endpoint.environmentId }
        : { kind: "service", serviceId: endpoint.serviceId! },
    },
  };
}

async function list(ctx: AppContext, scope: Scope): Promise<ApplicationList> {
  // Organization admins can link OAuth to a universe application. Hosting
  // mutations still require the application's exact scope.
  const filter = scope.admin && !scope.universe ? eq(applications.organizationId, scope.organizationId) : inScope(scope);
  const rows = await ctx.db.select({ app: applications, endpoint: endpoints, clientId: oauthApps.clientId })
    .from(applications).leftJoin(endpoints, eq(endpoints.applicationId, applications.id))
    .leftJoin(oauthApps, eq(oauthApps.applicationId, applications.id))
    .where(scope.admin ? filter : and(filter, eq(applications.enabled, true), isNotNull(endpoints.id)))
    .orderBy(applications.name, applications.id);
  const canPublish = scope.canConfigure && !!ctx.env.applicationBaseUrl &&
    (!scope.universe || scope.universe.universe.status === "active");
  const allowPublic = ctx.env.allowAnonymousApplications !== false;
  const services = canPublish ? (ctx.env.applicationServices ?? [])
    .filter(service => service.organizationId === scope.organizationId && service.universeId === scope.universeId)
    .map(service => ({ id: service.id, name: service.name, allowPublic: allowPublic && service.allowPublic })) : [];
  return { applications: rows.map(row => view(row.app, row.endpoint, row.clientId, scope)), services, canPublish, allowPublic };
}

// Serialize hosting changes with OAuth linking and deletion on the app row.
async function lockApplication(db: Pick<Db, "select">, scope: Scope, id: string) {
  const [app] = await db.select().from(applications).where(and(inScope(scope), eq(applications.id, id))).for("update");
  if (!app) throw new GateRefusal(404, "application not found");
  const [oauth] = await db.select({ clientId: oauthApps.clientId }).from(oauthApps).where(eq(oauthApps.applicationId, id));
  if (oauth && !scope.admin) throw new GateRefusal(403, "organization admin required to manage OAuth application hosting");
  return { app, clientId: oauth?.clientId ?? null };
}

async function enableIngress(ctx: AppContext, universe: UniverseAccess, environmentId: string, access: Endpoint["access"], base: URL) {
  const mode = access === "private" ? "universe" : "public";
  const { environment } = await universeClient(ctx, universe.universe, universe.caller)
    .call("environments/ingress/put", { environmentId, enabled: true, access: mode });
  const source = environment.source;
  const origin = source.type === "provisioned" && source.publicEndpoint;
  const url = origin && URL.parse(origin);
  if (environment.environmentId !== environmentId || environment.state !== "open" ||
      source.type !== "provisioned" || source.ingressAccess !== mode ||
      !url || url.origin !== origin || url.protocol !== "https:" || !url.host.endsWith(`.${base.host}`) ||
      !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(url.host.slice(0, -base.host.length - 1))) {
    throw new HTTPException(502, { message: "Runtime did not confirm the requested application endpoint" });
  }
  return url.origin;
}

async function disableIngress(ctx: AppContext, universe: UniverseAccess, endpoint: Endpoint) {
  const environmentId = endpoint.environmentId!;
  const client = universeClient(ctx, universe.universe, universe.caller);
  try {
    const { environment } = await client.call("environments/read", { environmentId });
    if (environment.environmentId !== environmentId) throw new GateRefusal(409, "environment mismatch");
    // Closed environments reject ingress changes. Never disable a replacement
    // route when cleaning up a stale publication.
    if (environment.state !== "open" || environment.source.type !== "provisioned" ||
        environment.source.publicEndpoint !== endpoint.origin ||
        environment.source.ingressAccess !== (endpoint.access === "private" ? "universe" : "public")) return;
    const result = await client.call("environments/ingress/put", { environmentId, enabled: false });
    if (result.environment.environmentId !== environmentId ||
        (result.environment.source.type === "provisioned" && result.environment.source.publicEndpoint)) {
      throw new GateRefusal(409, "Runtime did not remove the application endpoint");
    }
  } catch (error) {
    if (!(error instanceof LightspeedApiError && (error.kind === "gone" || error.kind === "notFound"))) throw error;
  }
}

async function publish(ctx: AppContext, c: ApiContext, scope: Scope, input: ApplicationPublication) {
  const { organizationId, universeId, universe } = scope;
  if (!ctx.env.applicationBaseUrl) throw new GateRefusal(409, "application gateway is not configured");
  if (universe && universe.universe.status !== "active") throw new GateRefusal(409, "universe is not active");
  const { target, access = "private" } = input;
  if (access === "public" && ctx.env.allowAnonymousApplications === false) throw new GateRefusal(403, "public access is disabled");
  if (target.kind === "service") {
    const service = approvedService(ctx, organizationId, universeId, target.serviceId);
    if (!service || (access === "public" && !service.allowPublic)) throw new GateRefusal(403, "service is not approved for this publication");
  } else {
    if (!universe) throw new GateRefusal(400, "environment publication requires a universe");
    // Match Runtime's environment ID grammar before using it in a resource path.
    if (!/^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,127}$/.test(target.environmentId)) {
      throw new GateRefusal(400, "invalid environment ID");
    }
  }

  const auth = getAuth(c);
  const base = new URL(ctx.env.applicationBaseUrl);
  return ctx.db.transaction(async tx => {
    let app: Application;
    let clientId: string | null = null;
    if (input.applicationId) {
      ({ app, clientId } = await lockApplication(tx, scope, input.applicationId));
      if (!clientId || !app.enabled) throw new GateRefusal(409, "expected an enabled OAuth application");
    } else {
      const [created] = await tx.insert(applications).values({ name: input.name, organizationId, universeId, createdBy: auth.actorId }).returning();
      app = created!;
    }
    // Reserve the unique environment and application before changing Runtime.
    // The provisional origin is never visible outside this transaction. On
    // collision, rolling back cannot disable another application's ingress.
    const [reserved] = await tx.insert(endpoints).values({
      applicationId: app.id, universeId, access, origin: `https://${randomUUID()}.${base.host}`,
      environmentId: target.kind === "environment" ? target.environmentId : null,
      serviceId: target.kind === "service" ? target.serviceId : null,
    }).returning();
    let endpoint = reserved!;
    if (target.kind === "environment") {
      const origin = await enableIngress(ctx, universe!, target.environmentId, access, base);
      await tx.update(endpoints).set({ origin }).where(eq(endpoints.id, endpoint.id));
      endpoint = { ...endpoint, origin };
    }
    await auditAsSubject(tx, auth, { action: "app.publish", targetId: app.id, universeId: universe?.universe.id,
      details: { organizationId, access, target: target.kind } });
    return view(app, endpoint, clientId, scope);
  });
}

async function unpublish(ctx: AppContext, c: ApiContext, scope: Scope, id: string) {
  await ctx.db.transaction(async tx => {
    const { clientId } = await lockApplication(tx, scope, id);
    const [endpoint] = await tx.select().from(endpoints).where(eq(endpoints.applicationId, id));
    if (!endpoint || endpoint.universeId !== scope.universeId) throw new GateRefusal(404, "publication not found");
    if (endpoint.environmentId !== null) {
      if (!scope.universe) throw new GateRefusal(409, "missing publication universe");
      await disableIngress(ctx, scope.universe, endpoint);
    }
    await tx.delete(schema.ingressGrants).where(eq(schema.ingressGrants.applicationId, id));
    await tx.delete(endpoints).where(eq(endpoints.applicationId, id));
    if (!clientId) await tx.delete(applications).where(eq(applications.id, id));
    await auditAsSubject(tx, getAuth(c), { action: "app.unpublish", targetId: id, universeId: scope.universe?.universe.id,
      details: { organizationId: scope.organizationId, access: endpoint.access } });
  });
}

export function applicationRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();
  for (const path of ["/universes/:id/applications", "/organizations/:orgId/applications"] as const) {
    app.get(path, async c => c.json(await list(ctx, await scopeFor(ctx, c))));
    app.post(path, async c => {
      const scope = await scopeFor(ctx, c);
      if (!scope.canConfigure) throw new GateRefusal(403, "application publication permission required");
      const body = await parseBody(c, applicationPublicationSchema);
      if (!body.ok) return body.response;
      return c.json({ application: await publish(ctx, c, scope, body.data) }, 201);
    });
    app.delete(`${path}/:appId/publication`, async c => {
      const scope = await scopeFor(ctx, c);
      if (!scope.canConfigure) throw new GateRefusal(403, "application publication permission required");
      const id = z.uuid().safeParse(c.req.param("appId"));
      if (!id.success) throw new GateRefusal(400, "invalid application ID");
      await unpublish(ctx, c, scope, id.data);
      return c.json({ unpublished: true });
    });
  }
  return app;
}
