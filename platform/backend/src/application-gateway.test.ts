import { eq } from "drizzle-orm";
import { decodeJwt } from "jose";
import { createHash } from "node:crypto";
import * as http from "node:http";
import { once } from "node:events";
import type { AddressInfo } from "node:net";
import { afterAll, beforeAll, expect, it } from "vitest";
import { platformServer } from "./application-gateway.js";
import { identityEnv, identityFixture, responseCookies } from "../test/identity-fixture.js";
import { schema } from "@lightspeed-ai/platform-db";

const host = "dashboard.apps.example.test";
const universeId = "11111111-1111-4111-8111-111111111111";
const serviceHost = "service.apps.example.test";
const serviceApp = crypto.randomUUID();
const privateApp = crypto.randomUUID();
const publicApp = crypto.randomUUID();
const runtimeCalls: string[] = [];
let runtimeOverride: Partial<Record<"access" | "universeId" | "environmentId" | "origin", string>> | undefined;
const management = "platform.example.test";
const port = (server: http.Server) => (server.address() as AddressInfo).port;
const url = (server: http.Server) => `http://127.0.0.1:${port(server)}`;
const providerCalls: http.IncomingMessage[] = [];
const provider = http.createServer(async (req, res) => {
  providerCalls.push(req);
  res.setHeader("set-cookie", ["app=test", "__Host-lightspeed-ingress=bad", "shared=bad; Domain=example.test"]);
  res.setHeader("x-lightspeed-route", "leaked");
  res.setHeader("x-lightspeed-identity", "leaked");
  res.setHeader("x_lightspeed_identity", "leaked");
  res.setHeader("access-control-allow-origin", "*");
  res.write("app:");
  for await (const chunk of req) res.write(chunk);
  res.end();
});
provider.on("upgrade", (req, socket) => {
  providerCalls.push(req);
  const accept = createHash("sha1").update(`${req.headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
  socket.on("error", () => socket.destroy());
  const handshake = `HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: ${accept}\r\n`;
  if (req.url === "/ws?q=1") {
    socket.write(handshake + "Sec-WebSocket-Protocol: board\r\n\r\n");
    // A masked client text frame carrying "hi". Respond with an unmasked echo.
    const expected = Buffer.from([0x81, 0x82, 1, 2, 3, 4, 0x68 ^ 1, 0x69 ^ 2]);
    let received = Buffer.alloc(0);
    socket.on("data", chunk => {
      received = Buffer.concat([received, chunk]);
      if (received.length >= expected.length) socket.end(received.equals(expected) ? Buffer.from([0x81, 2, 0x68, 0x69]) : Buffer.from("wrong"));
    });
    return;
  }
  socket.end(handshake + "\r\nhello");
});
const runtime = http.createServer(async (req, res) => {
  if (req.url !== "/api/v1/internal/application-route" || req.method !== "POST" || req.headers.authorization !== "Bearer deployment") {
    res.writeHead(401).end(); return;
  }
  let body = "";
  for await (const chunk of req) body += chunk;
  const origin = JSON.parse(body).origin;
  runtimeCalls.push(origin);
  if (origin !== `https://${host}` && origin !== "https://public.apps.example.test") { res.writeHead(404).end(); return; }
  res.end(JSON.stringify({ universeId, environmentId: origin === `https://${host}` ? "env" : "public-env", access: origin === `https://${host}` ? "universe" : "public",
    endpoint: `${url(provider)}/application`, ticket: "scoped", ...runtimeOverride }));
});
let gateway: http.Server;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let key: string;
let admin: string;
let userId: string;
beforeAll(async () => {
  for (const server of [provider, runtime]) await once(server.listen(0, "127.0.0.1"), "listening");
  fixture = await identityFixture({ ...identityEnv, oidc: null, baseUrl: `https://${management}`,
    applicationServices: [{ id: "board", name: "Board", organizationId: "org", universeId: null, origin: url(provider), allowPublic: false }],
    internalOrigin: "http://app:3000", applicationBaseUrl: "https://apps.example.test", lightspeedApiUrl: `${url(runtime)}/api/v1`, lightspeedApiToken: "deployment" });
  admin = responseCookies(await fixture.request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
  const created = await fixture.request("/api/v1/platform/credentials", { name: "app" }, admin);
  key = (await created.json() as { secret: string }).secret;
  const [user] = await fixture.db.select().from(schema.user);
  await fixture.db.insert(schema.organization).values({ id: "org", name: "Test", slug: "org", createdAt: new Date() });
  await fixture.db.insert(schema.universes).values({ organizationId: "org", name: "Test", handle: "test", lightspeedUniverseId: universeId, createdBy: user!.id });
  userId = user!.id;
  await fixture.db.insert(schema.applications).values([
    { id: privateApp, organizationId: "org", universeId, name: "Private", createdBy: userId },
    { id: publicApp, organizationId: "org", universeId, name: "Public", createdBy: userId },
    { id: serviceApp, organizationId: "org", name: "Board", createdBy: userId },
  ]);
  await fixture.db.insert(schema.applicationEndpoints).values([
    { applicationId: privateApp, universeId, origin: `https://${host}`, environmentId: "env", access: "private" },
    { applicationId: publicApp, universeId, origin: "https://public.apps.example.test", environmentId: "public-env", access: "public" },
    { applicationId: serviceApp, origin: `https://${serviceHost}`, serviceId: "board", access: "private" },
  ]);
  gateway = platformServer({ ...fixture, pool: {} as never }, fixture.app.fetch);
  await once(gateway.listen(0, "127.0.0.1"), "listening");
}, 30000);
afterAll(async () => {
  for (const server of [gateway, provider, runtime]) server?.close();
  await fixture?.postgres.close();
});

async function send(authority: string, path: string, headers = {}, body?: string) {
  const req = http.request(url(gateway) + path, { method: body ? "POST" : "GET", headers: { host: authority, ...headers } });
  const result = once(req, "response");
  req.end(body);
  const [response] = await result as [http.IncomingMessage];
  let text = "";
  for await (const chunk of response) text += chunk;
  return { status: response.statusCode, headers: response.headers, text };
}

it("authorizes on-demand TLS only on the internal authority, without contacting the guest", async () => {
  const path = "/.well-known/lightspeed-ingress-authorization?domain=";
  for (const valid of [host, "public.apps.example.test", serviceHost]) {
    expect(await send("app:3000", path + valid)).toMatchObject({ status: 204, text: "" });
  }
  for (const invalid of ["", "unknown.apps.example.test", "other.test", `${host}&domain=${host}`, `${host}:443`]) {
    expect((await send("app:3000", path + invalid)).status).toBe(404);
  }
  for (const authority of [management, host, "localhost"]) {
    expect((await send(authority, path + host, { "x-forwarded-host": "app:3000" })).status).toBe(404);
  }
  expect((await send("app:3000", "/api/login-config")).status).toBe(200);
  expect(providerCalls).toHaveLength(0);
});

it("separates Platform and application hosts and fails closed before dialing a provider", async () => {
  expect((await send(management, "/health")).text).toBe('{"ok":true}');
  expect((await send("unknown.apps.example.test", "/health")).status).toBe(404);
  expect((await send(host, "/api/login-config", { "x-forwarded-host": management })).status).toBe(401);
  expect((await send(host, "/", { authorization: `Bearer ${key}`, origin: "https://other.apps.example.test" })).status).toBe(403);
  expect((await send(host, "/.lightspeed/me", { authorization: `Bearer ${key}` })).text).toContain('"principal"');
  expect(providerCalls).toHaveLength(0);
});

it("streams on a fixed internal path with only the scoped ticket and signed identity", async () => {
  const response = await send(host, "/api/run?a=1", { authorization: `Bearer ${key}`, "x-lightspeed-route": "fake",
    "x-lightspeed-identity": "forged", cookie: "theme=dark; __Host-lightspeed-ingress=secret; better-auth.session_token=secret" }, "hello");
  expect(response).toMatchObject({ status: 200, text: "app:hello", headers: { "set-cookie": ["app=test"], "cache-control": "private, no-store" } });
  for (const name of ["x-lightspeed-route", "x-lightspeed-identity", "x_lightspeed_identity"]) {
    expect(response.headers[name]).toBeUndefined();
  }
  expect(response.headers["access-control-allow-origin"]).toBeUndefined();
  const req = providerCalls.at(-1)!;
  expect(req.url).toBe("/application");
  expect(req.headers).toMatchObject({ "x-lightspeed-route": "scoped", "x-lightspeed-path": "/api/run?a=1", cookie: "theme=dark",
    "x-lightspeed-identity": expect.stringMatching(/^eyJ/) });
  expect(req.headers.authorization).toBeUndefined();
});

it("keeps public app auth but not Platform keys, and enforces the deployment switch on existing routes", async () => {
  const publicHost = "public.apps.example.test";
  await send(publicHost, "/", { authorization: "Bearer app-token" });
  expect(providerCalls.at(-1)!.headers.authorization).toBe("Bearer app-token");
  await send(publicHost, "/", { authorization: `Bearer ${key}` });
  expect(providerCalls.at(-1)!.headers.authorization).toBeUndefined();
  fixture.env.allowAnonymousApplications = false;
  expect((await send(publicHost, "/")).status).toBe(403);
  fixture.env.allowAnonymousApplications = true;
});

it("authenticates a WebSocket handshake and tunnels the initial upstream bytes", async () => {
  const req = http.request(url(gateway) + "/socket", { headers: { host, connection: "Upgrade", upgrade: "websocket",
    authorization: `Bearer ${key}`, "sec-websocket-version": "13", "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==" } });
  const upgraded = once(req, "upgrade");
  req.end();
  const [, socket, head] = await upgraded;
  const data = head.length ? head : (await once(socket, "data"))[0];
  socket.destroy();
  expect(data.toString()).toBe("hello");
  expect(providerCalls.at(-1)!.headers["x-lightspeed-identity"]).toMatch(/^eyJ/);
  expect(providerCalls.at(-1)!.headers.authorization).toBeUndefined();
});

const ask = (domain: string) => send("app:3000", "/.well-known/lightspeed-ingress-authorization?domain=" + domain);
const serviceOrigin = `https://${serviceHost}`;
const serviceEndpoint = eq(schema.applicationEndpoints.applicationId, serviceApp);
const application = (id: string) => eq(schema.applications.id, id);

it("rejects unpublished, disabled, mismatched and inactive registrations before any runtime or guest call", async () => {
  const calls = runtimeCalls.length;
  const guests = providerCalls.length;
  const { db } = fixture;
  await db.insert(schema.organization).values({ id: "another", name: "Another", slug: "another", createdAt: new Date() });
  async function refused() {
    expect((await ask(host)).status).toBe(404);
    expect((await send(host, "/", { authorization: `Bearer ${key}` })).status).toBe(404);
  }
  try {
    await db.update(schema.applications).set({ enabled: false }).where(application(privateApp));
    await refused();
    await db.update(schema.applications).set({ enabled: true, organizationId: "another" }).where(application(privateApp));
    await refused();
    await db.update(schema.applications).set({ organizationId: "org" }).where(application(privateApp));
    await db.update(schema.universes).set({ status: "archived" }).where(eq(schema.universes.lightspeedUniverseId, universeId));
    await refused();
    await db.update(schema.universes).set({ status: "active" }).where(eq(schema.universes.lightspeedUniverseId, universeId));
    await db.update(schema.applicationEndpoints).set({ universeId: crypto.randomUUID() }).where(eq(schema.applicationEndpoints.applicationId, privateApp));
    await refused();
    expect((await ask("unpublished.apps.example.test")).status).toBe(404);
    expect(runtimeCalls).toHaveLength(calls);
    expect(providerCalls).toHaveLength(guests);
  } finally {
    await db.update(schema.applications).set({ enabled: true, organizationId: "org" }).where(application(privateApp));
    await db.update(schema.universes).set({ status: "active" }).where(eq(schema.universes.lightspeedUniverseId, universeId));
    await db.update(schema.applicationEndpoints).set({ universeId }).where(eq(schema.applicationEndpoints.applicationId, privateApp));
  }
});

it("requires the live runtime binding to agree with the publication for TLS and traffic", async () => {
  const calls = providerCalls.length;
  try {
    for (const mismatch of [{ access: "public" }, { environmentId: "changed" },
      { universeId: crypto.randomUUID() }, { origin: "https://other.apps.example.test" }]) {
      runtimeOverride = mismatch;
      expect((await ask(host)).status).toBe(404);
      expect((await send(host, "/", { authorization: `Bearer ${key}` })).status).toBe(404);
    }
    expect(providerCalls).toHaveLength(calls);
  } finally { runtimeOverride = undefined; }
});

it("checks live service scope and both public switches on certificate and application requests", async () => {
  const service = fixture.env.applicationServices![0]!;
  const calls = runtimeCalls.length;
  try {
    for (const change of [{ organizationId: "other" }, { universeId }, { id: "other" }]) {
      fixture.env.applicationServices = [{ ...service, ...change }];
      expect((await ask(serviceHost)).status).toBe(404);
      expect((await send(serviceHost, "/")).status).toBe(404);
    }
    fixture.env.applicationServices = [service];
    await fixture.db.update(schema.applicationEndpoints).set({ access: "public" }).where(serviceEndpoint);
    expect((await ask(serviceHost)).status).toBe(404);
    expect((await send(serviceHost, "/")).status).toBe(404);
    fixture.env.applicationServices = [{ ...service, allowPublic: true }];
    fixture.env.allowAnonymousApplications = false;
    expect((await ask(serviceHost)).status).toBe(403);
    expect((await send(serviceHost, "/")).status).toBe(403);
    fixture.env.allowAnonymousApplications = true;
    expect((await ask(serviceHost)).status).toBe(204);
    expect((await send(serviceHost, "/open?x=1", { authorization: "Bearer app" })).status).toBe(200);
    const upstream = providerCalls.at(-1)!;
    expect(upstream.url).toBe("/open?x=1");
    expect(upstream.headers.authorization).toBe("Bearer app");
    expect(upstream.headers["x-lightspeed-identity"]).toBeUndefined();
    expect(upstream.headers["x-lightspeed-route"]).toBeUndefined();
    expect(runtimeCalls).toHaveLength(calls);
  } finally {
    fixture.env.applicationServices = [service];
    fixture.env.allowAnonymousApplications = true;
    await fixture.db.update(schema.applicationEndpoints).set({ access: "private" }).where(serviceEndpoint);
  }
});

const wsHeaders = { connection: "Upgrade", upgrade: "websocket",
  "sec-websocket-version": "13", "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==" };

it("requires actual org membership through login, callback, requests and direct WebSocket upgrades", async () => {
  const calls = runtimeCalls.length;
  const { db } = fixture;
  const navigate = { "sec-fetch-mode": "navigate", "sec-fetch-dest": "document" };
  const membership = { id: "org-member", organizationId: "org", userId, role: "member", createdAt: new Date() };
  const remove = () => db.delete(schema.member).where(eq(schema.member.id, membership.id));
  const join = () => db.insert(schema.member).values(membership);
  const started = await send(serviceHost, "/work?q=1", navigate);
  expect(started.status).toBe(303);
  const login = new URL(started.headers.location!);
  const nonce = started.headers["set-cookie"]![0]!.split(";")[0]!;
  // This principal is a deployment admin but initially has no role here.
  expect((await fixture.request(login.pathname, undefined, admin)).status).toBe(403);
  expect((await send(serviceHost, "/", { authorization: `Bearer ${key}` })).status).toBe(403);
  await join();
  try {
    const signedIn = await fixture.request(login.pathname, undefined, admin);
    expect(signedIn.status).toBe(303);
    const callback = new URL(signedIn.headers.get("location")!);
    expect(callback.origin).toBe(serviceOrigin);
    const exchange = () => send(serviceHost, callback.pathname + callback.search, { ...navigate, cookie: nonce });
    await db.update(schema.applications).set({ enabled: false }).where(application(serviceApp));
    expect((await exchange()).status).toBe(404);
    await db.update(schema.applications).set({ enabled: true }).where(application(serviceApp));
    await remove();
    expect((await exchange()).status).toBe(403);
    await join();
    const session = await exchange();
    expect(session.status).toBe(303);
    expect(session.headers.location).toBe("/work?q=1");
    expect((await exchange()).status).toBe(401);
    const cookie = session.headers["set-cookie"]![1]!.split(";")[0]!;
    const binding = { organizationId: "org", applicationId: serviceApp, universe: null };
    const me = await send(serviceHost, "/.lightspeed/me", { cookie });
    expect(JSON.parse(me.text)).toMatchObject({ ...binding, principal: { kind: "user", id: userId } });
    const headers = { origin: serviceOrigin, cookie: cookie + "; theme=dark",
      "x-lightspeed-identity": "fake", "x-lightspeed-route": "fake", "x-lightspeed-path": "fake" };
    expect((await send(serviceHost, "/work?x=%26", headers, "data")).text).toBe("app:data");
    const direct = providerCalls.at(-1)!;
    expect(direct.url).toBe("/work?x=%26");
    expect(direct.headers.cookie).toBe("theme=dark");
    expect(decodeJwt(String(direct.headers["x-lightspeed-identity"]))).toMatchObject({ ...binding, aud: serviceOrigin, environmentId: null });
    expect(direct.headers["x-lightspeed-route"]).toBeUndefined();
    expect(direct.headers["x-lightspeed-path"]).toBeUndefined();
    expect((await send(serviceHost, "/ws", { ...wsHeaders, cookie })).status).toBe(403);
    expect((await send(serviceHost, "/ws", { ...wsHeaders, cookie, origin: `https://${host}` })).status).toBe(403);
    const req = http.request(url(gateway) + "/ws?q=1", {
      headers: { host: serviceHost, ...headers, ...wsHeaders, "sec-websocket-protocol": "board" },
    });
    const upgraded = once(req, "upgrade");
    req.end();
    const [handshake, socket] = await upgraded;
    expect(handshake.headers["sec-websocket-protocol"]).toBe("board");
    socket.write(Buffer.from([0x81, 0x82, 1, 2, 3, 4, 0x68 ^ 1, 0x69 ^ 2]));
    const frames: Buffer[] = [];
    for await (const chunk of socket) frames.push(chunk);
    expect(Buffer.concat(frames)).toEqual(Buffer.from([0x81, 2, 0x68, 0x69]));
    const ws = providerCalls.at(-1)!;
    expect(ws.url).toBe("/ws?q=1");
    expect(ws.headers["sec-websocket-protocol"]).toBe("board");
    expect(ws.headers["x-lightspeed-route"]).toBeUndefined();
    expect(ws.headers["x-lightspeed-path"]).toBeUndefined();
    expect(ws.headers.cookie).toBe("theme=dark");
    expect(decodeJwt(String(ws.headers["x-lightspeed-identity"]))).toMatchObject(binding);
    await remove();
    expect((await send(serviceHost, "/ws", { ...wsHeaders, ...headers })).status).toBe(403);
    expect((await send(serviceHost, "/.lightspeed/me", { cookie })).status).toBe(403);
    expect(runtimeCalls).toHaveLength(calls);
  } finally {
    await remove();
    await db.update(schema.applications).set({ enabled: true }).where(application(serviceApp));
  }
});

it("enforces organization and credential limits on private service keys including WS", async () => {
  const [worker] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: "org", name: "Org worker", role: "member" }).returning();
  async function create(restrictions: Record<string, unknown>) {
    const created = await fixture.request(`/api/v1/platform/organizations/org/service-users/${worker!.id}/credentials`, {
      name: "Board", restrictions,
    }, admin);
    expect(created.status, await created.clone().text()).toBe(201);
    return { authorization: `Bearer ${(await created.json() as { secret: string }).secret}` };
  }
  for (const restrictions of [{ readOnly: true }, { universeIds: [universeId] }, { operations: ["environments/read"] }]) {
    const limited = await create(restrictions);
    expect((await send(serviceHost, "/.lightspeed/me", limited)).status).toBe(403);
    expect((await send(serviceHost, "/ws", { ...wsHeaders, ...limited })).status).toBe(403);
  }
  const allowed = await create({ operations: ["applications/access"] });
  const me = await send(serviceHost, "/.lightspeed/me", allowed);
  expect(JSON.parse(me.text)).toEqual({ applicationId: serviceApp, organizationId: "org", universe: null,
    principal: { kind: "serviceUser", id: worker!.id, name: "Org worker" } });
  await fixture.db.update(schema.serviceUsers).set({ enabled: false }).where(eq(schema.serviceUsers.id, worker!.id));
  expect((await send(serviceHost, "/", allowed)).status).toBe(401);
});

it("routes universe services directly only with the approved scope and current universe authority", async () => {
  const calls = runtimeCalls.length;
  const [service] = fixture.env.applicationServices!;
  const scopedHost = "scoped.apps.example.test";
  const scoped = { ...service!, id: "scoped", universeId };
  const id = crypto.randomUUID();
  await fixture.db.insert(schema.applications).values({ id, organizationId: "org", universeId, name: "Scoped", createdBy: userId });
  await fixture.db.insert(schema.applicationEndpoints).values({ applicationId: id, universeId,
    origin: `https://${scopedHost}`, serviceId: scoped.id, access: "private" });
  try {
    fixture.env.applicationServices = [service!, { ...scoped, universeId: null }];
    expect((await ask(scopedHost)).status).toBe(404);
    fixture.env.applicationServices = [service!, scoped];
    expect((await ask(scopedHost)).status).toBe(204);
    const auth = { authorization: `Bearer ${key}` };
    const me = await send(scopedHost, "/.lightspeed/me", auth);
    expect(JSON.parse(me.text)).toMatchObject({ applicationId: id, organizationId: "org", universe: { id: universeId } });
    expect((await send(scopedHost, "/reports", auth)).status).toBe(200);
    const direct = providerCalls.at(-1)!;
    expect(direct.url).toBe("/reports");
    expect(direct.headers["x-lightspeed-route"]).toBeUndefined();
    expect(direct.headers.authorization).toBeUndefined();
    await fixture.db.delete(schema.applicationEndpoints).where(eq(schema.applicationEndpoints.applicationId, id));
    expect((await send(scopedHost, "/reports", auth)).status).toBe(404);
    expect((await ask(scopedHost)).status).toBe(404);
    expect(runtimeCalls).toHaveLength(calls);
  } finally {
    fixture.env.applicationServices = [service!];
    await fixture.db.delete(schema.applications).where(application(id));
  }
});
