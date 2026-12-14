import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { createServer } from "node:http";
import { once } from "node:events";
import type { AddressInfo } from "node:net";
import { schema } from "@lightspeed-ai/platform-db";
import type { ApplicationView } from "@lightspeed-ai/platform-shared";
import { afterAll, beforeAll, expect, it } from "vitest";
import { identityEnv, identityFixture, responseCookies } from "../test/identity-fixture.js";
import { resolveRoute } from "./ingress.js";

// Exercise the manual publication, OAuth and gateway boundaries together,
// through the browser API rather than manufacturing a gateway route.
const org = "lifecycle";
const universeId = "11111111-1111-4111-8111-111111111111";
const runtime = createServer((request, response) => {
  response.setHeader("content-type", "application/json");
  if (request.url === "/api/v1/connection") {
    response.end(JSON.stringify({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION }));
    return;
  }
  if (request.url === `/api/v1/universes/${universeId}/environments/work/close` && request.method === "POST") {
    response.end(JSON.stringify({ environment: { environmentId: "work", state: "closing" } }));
  } else response.writeHead(404).end();
});
const applications = `/api/ui/organizations/${org}/applications`;
const oauth = `/api/v1/platform/organizations/${org}/apps`;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let admin: string;
const service = { id: "sales", name: "Sales", origin: "http://reporting:8000", organizationId: org, universeId: null, allowPublic: false };

beforeAll(async () => {
  await once(runtime.listen(0, "127.0.0.1"), "listening");
  fixture = await identityFixture({ ...identityEnv, oidc: null, baseUrl: "https://platform.example.test",
    applicationBaseUrl: "https://apps.example.test", applicationServices: [service],
    lightspeedApiUrl: `http://127.0.0.1:${(runtime.address() as AddressInfo).port}/api/v1`, lightspeedApiToken: "runtime" });
  const { db, request } = fixture;
  admin = responseCookies(await request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
  const [user] = await db.select().from(schema.user);
  await db.insert(schema.organization).values({ id: org, slug: org, name: "Lifecycle", createdAt: new Date() });
  await db.insert(schema.member).values({ id: "admin", role: "admin", userId: user!.id, organizationId: org, createdAt: new Date() });
  await db.insert(schema.universes).values({ lightspeedUniverseId: universeId, organizationId: org, name: "Sales", handle: "sales" });
}, 30000);
afterAll(async () => { runtime.close(); await fixture?.postgres.close(); });

it("uses one identity from manual publication through OAuth, disabling and unpublishing", async () => {
  const { request } = fixture;
  const ctx = { ...fixture, pool: {} as never };
  const name = "Sales";
  const publication = await request(applications, { name, target: { kind: "service", serviceId: service.id } }, admin);
  expect(publication.status, await publication.clone().text()).toBe(201);
  const { application } = await publication.json() as { application: ApplicationView };
  expect(application.clientId).toBeNull();
  const { origin } = application.endpoint!;
  expect(await resolveRoute(ctx, origin)).toMatchObject({ applicationId: application.id, access: "private", endpoint: service.origin });
  const registration = await request(`${applications}/${application.id}/oauth`, { name,
    redirectUris: [`${origin}/callback`], universes: { kind: "organization" } }, admin);
  expect(registration.ok, await registration.clone().text()).toBe(true);
  const { app: { clientId } } = await registration.json() as { app: { clientId: string } };
  const list = async () => (await (await request(applications, undefined, admin)).json() as { applications: ApplicationView[] }).applications;
  expect(await list()).toMatchObject([{ id: application.id, clientId, endpoint: { origin } }]);
  expect((await request(`${oauth}/${clientId}`, { enabled: false }, admin, "PATCH")).ok).toBe(true);
  expect(await resolveRoute(ctx, origin)).toMatchObject({ status: 404 });
  expect((await request(`${oauth}/${clientId}`, { enabled: true }, admin, "PATCH")).ok).toBe(true);
  expect(await resolveRoute(ctx, origin)).toMatchObject({ applicationId: application.id });
  expect((await request(`${applications}/${application.id}/publication`, undefined, admin, "DELETE")).ok).toBe(true);
  expect(await resolveRoute(ctx, origin)).toMatchObject({ status: 404 });
  expect(await list()).toMatchObject([{ id: application.id, clientId, endpoint: null }]);
  expect((await request(`${oauth}/${clientId}`, undefined, admin, "DELETE")).ok).toBe(true);
  expect(await list()).toEqual([]);
});

it.each(["ui", "v1"])("retires the environment-bound application on close through %s", async api => {
  const { db, request } = fixture;
  const [app] = await db.insert(schema.applications).values({ organizationId: org, universeId, name: "Preview", createdBy: "test" }).returning();
  await db.insert(schema.applicationEndpoints).values({ applicationId: app!.id, universeId, environmentId: "work", access: "private", origin: "https://work.apps.example.test" });
  const path = `/api/${api}/universes/sales/environments/work`;
  const response = api === "ui" ? await request(path, undefined, admin, "DELETE") : await request(`${path}/close`, {}, admin);
  expect(response.ok, await response.clone().text()).toBe(true);
  expect(await db.select().from(schema.applicationEndpoints)).toHaveLength(0);
  expect(await db.select().from(schema.applications)).toHaveLength(0);
});
