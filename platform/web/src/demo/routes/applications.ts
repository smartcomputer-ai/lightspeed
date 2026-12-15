/// Applications in the demo: environments published by hand at an address
/// the demo assigns, private unless public is chosen. The demo has no
/// approved services, and an OAuth integration needs a deployed Platform to issue secrets.
import { Hono } from "hono";
import type { Context } from "hono";
import { applicationPublicationSchema, type ApplicationList, type ApplicationView } from "@lightspeed-ai/platform-shared";
import { demoOrganizationActions, demoUniverseActions } from "../access";
import type { DemoApplication, DemoStore, UniverseState } from "../store";
import { availableProviderIds } from "./provider-distribution";
import { providerTemplates } from "./environments";
import { badRequest, conflict, notFound, readBody } from "./common";

const DEMO_APPLICATION_DOMAIN = "apps.lightspeed.demo";

export function applicationRoutes(store: DemoStore) {
  const app = new Hono();

  const organizationAdmin = (organizationId: string) => {
    const role = store.organizations.get(organizationId)?.role
      ?? [...store.universes.values()].find((state) => state.universe.organizationId === organizationId)?.universe.organizationRole;
    return demoOrganizationActions(store, role).has("manageServiceUsers");
  };
  const universeOf = (application: DemoApplication) =>
    [...store.universes.values()].find((state) => state.universe.lightspeedUniverseId === application.universeId);
  const canManage = (application: DemoApplication) => {
    const state = universeOf(application);
    return state ? demoUniverseActions(store, state).has("configureResource") : organizationAdmin(application.organizationId);
  };
  const view = (application: DemoApplication): ApplicationView => ({ ...application, canManage: canManage(application) });
  const list = (applications: DemoApplication[], canPublish: boolean): ApplicationList => ({
    applications: applications.sort((a, b) => a.name.localeCompare(b.name)).map(view),
    services: [],
    canPublish,
    allowPublic: true,
  });
  const universeFor = (c: Context): UniverseState | null => store.universe(c.req.param("id")!);
  const universeApplications = (state: UniverseState) =>
    [...store.applications.values()].filter((application) => application.universeId === state.universe.lightspeedUniverseId);

  app.get("/universes/:id/applications", (c) => {
    const state = universeFor(c);
    if (!state || !demoUniverseActions(store, state).has("read")) return notFound(c);
    return c.json(list(universeApplications(state), demoUniverseActions(store, state).has("configureResource")));
  });

  app.post("/universes/:id/applications", async (c) => {
    const state = universeFor(c);
    if (!state || !demoUniverseActions(store, state).has("read")) return notFound(c);
    if (!demoUniverseActions(store, state).has("configureResource")) return c.json({ error: "Operator access required" }, 403);
    const parsed = applicationPublicationSchema.safeParse(await readBody(c));
    if (!parsed.success) return badRequest(c, "invalid publication");
    const { name, access = "private", target } = parsed.data;
    if (target.kind !== "environment") return badRequest(c, "service is not approved for this universe");
    const environment = state.environments.get(target.environmentId);
    if (!environment) return notFound(c, "environment not found");
    const source = environment.source;
    if (source.type !== "provisioned" || environment.state !== "open") {
      return badRequest(c, "only an open provisioned environment can be published");
    }
    if (!availableProviderIds(store, state).has(source.providerId)) return badRequest(c, "environment provider access revoked");
    const template = providerTemplates(state, source.providerId).find((candidate) =>
      candidate.providerId === source.providerId && candidate.templateId === source.templateId);
    if (!template?.publicIngress) return badRequest(c, "this environment's template does not support applications");
    if (universeApplications(state).some((application) => application.endpoint?.target.kind === "environment" &&
        application.endpoint.target.environmentId === target.environmentId)) {
      return conflict(c, "this environment is already published");
    }
    const application: DemoApplication = {
      id: crypto.randomUUID(),
      organizationId: state.universe.organizationId ?? "demo-organization",
      universeId: state.universe.lightspeedUniverseId,
      name,
      enabled: true,
      clientId: null,
      endpoint: { origin: `https://${crypto.randomUUID()}.${DEMO_APPLICATION_DOMAIN}`, access, target },
    };
    store.applications.set(application.id, application);
    return c.json({ application: view(application) }, 201);
  });

  app.delete("/universes/:id/applications/:applicationId/publication", (c) => {
    const state = universeFor(c);
    const application = store.applications.get(c.req.param("applicationId"));
    if (!state || !application || application.universeId !== state.universe.lightspeedUniverseId) return notFound(c);
    if (!demoUniverseActions(store, state).has("configureResource")) return c.json({ error: "Operator access required" }, 403);
    if (application.clientId) store.applications.set(application.id, { ...application, endpoint: null });
    else store.applications.delete(application.id);
    return c.json({ unpublished: true });
  });

  // Administrators see every application of the organization, members its
  // organization-wide ones.
  app.get("/organizations/:organizationId/applications", (c) => {
    const organizationId = c.req.param("organizationId");
    const admin = organizationAdmin(organizationId);
    const applications = [...store.applications.values()].filter((application) =>
      application.organizationId === organizationId && (admin || !application.universeId));
    return c.json(list(applications, admin));
  });
  app.post("/organizations/:organizationId/applications", (c) =>
    badRequest(c, "service is not approved for this organization"));
  app.post("/organizations/:organizationId/applications/:applicationId/oauth", (c) =>
    badRequest(c, "OAuth integrations require a deployed Platform. The demo cannot issue client secrets."));
  return app;
}
