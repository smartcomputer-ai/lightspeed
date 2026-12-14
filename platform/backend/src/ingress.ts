// Private application ingress, authorized in process. The application gateway
// resolves a host to a route and asks `ingressGateway` whether to forward each
// request. A browser visits the Platform origin only to sign in; the
// application origin holds an opaque, host-only handle that is never a
// Platform session. The provider and guest never receive the visitor’s
// Platform credentials; private guests receive only a short-lived signed assertion.
import { createHash, createPrivateKey, createPublicKey, hkdfSync, randomBytes } from "node:crypto";
import { SignJWT } from "jose";
import { and, eq, gt, isNull, lte } from "drizzle-orm";
import { Hono } from "hono";
import { HTTPException } from "hono/http-exception";
import { z } from "zod";
import { APPLICATION_ACCESS_OPERATION } from "@lightspeed-ai/platform-shared";
import { schema } from "@lightspeed-ai/platform-db";
import { principalAllowed, sessionAllowed } from "./auth-access.js";
import { enforceRestrictions, principalIdentity, type AuthContext } from "./auth-context.js";
import { PERSONAL_KEY_PREFIX, SERVICE_USER_KEY_PREFIX } from "./api-key-config.js";
import { authenticateRequest } from "./authentication.js";
import { hasPlatformAdminRole, type AppContext } from "./context.js";
import { universeForPrincipal } from "./routes/universes.js";
import { clientOptions } from "./runtime-client.js";
import { approvedService } from "./application-services.js";
import { organizationForPrincipal } from "./organization-access.js";

/** A live application route, as the gateway resolved it from the request host. */
export interface ApplicationRoute {
  applicationId: string;
  organizationId: string;
  universeId: string | null;
  environmentId: string | null;
  /** The application's HTTPS origin: the audience of its assertions. */
  origin: string;
  access: "public" | "private";
  endpoint: string;
  ticket: string | null;
}

/** Forward with this assertion (null on a public route), or answer with the response. */
export type IngressDecision = Response | { assertion: string | null };

export const INGRESS_SESSION_COOKIE = "__Host-lightspeed-ingress";
export const INGRESS_NONCE_COOKIE = "__Host-lightspeed-nonce";
export const INGRESS_CALLBACK_PATH = "/.lightspeed/callback";
export const INGRESS_IDENTITY_PATH = "/.lightspeed/me";
const LOGIN_PATH = "/api/ingress/login/";
const LOGIN_SECONDS = 600;
const CODE_SECONDS = 60;
const SESSION_SECONDS = 3600;

const grants = schema.ingressGrants;
const ticket = z.string().regex(/^[A-Za-z0-9_-]{43}$/);
const urlSafe = (value: string) => /^[A-Za-z0-9_-]+$/.test(value);
const issue = () => randomBytes(32).toString("base64url");
const digest = (value: string) => createHash("sha256").update(value).digest("hex");
const expires = (seconds: number) => new Date(Date.now() + seconds * 1_000);
const status = (code: number) => new Response(null, { status: code });

type Target = Pick<ApplicationRoute, "applicationId" | "organizationId" | "universeId" | "environmentId" | "origin">;
type Principal = { kind: "user" | "serviceUser"; id: string; name: string };
type Identity = { applicationId: string; organizationId: string; principal: Principal; universe: { id: string; role: string } | null; user?: { id: string; name: string } };

function valid(stage: typeof grants.$inferSelect.stage, value: string) {
  return and(eq(grants.stage, stage), eq(grants.digest, digest(value)), gt(grants.expiresAt, new Date()));
}

const resolved = z.object({
  origin: z.string().optional(), universeId: z.uuid(), environmentId: z.string().min(1), access: z.enum(["public", "universe"]),
  endpoint: z.string().refine(value => {
    const url = URL.parse(value);
    return url && ["http:", "https:"].includes(url.protocol) && !url.username && !url.password &&
      !url.search && !url.hash && url.pathname.endsWith("/application");
  }), ticket: z.string().min(1),
});

// Only a deployment-authenticated runtime lookup supplies the provider URL.
// No visitor headers, paths, cookies or credentials are sent to the runtime.
export async function resolveRoute(ctx: AppContext, origin: string): Promise<ApplicationRoute | Response> {
  const { applications, applicationEndpoints: endpoints, organization, universes } = schema;
  const [row] = await ctx.db.select({
    applicationId: applications.id, organizationId: applications.organizationId, universeId: applications.universeId,
    endpointUniverse: endpoints.universeId, environmentId: endpoints.environmentId, serviceId: endpoints.serviceId,
    access: endpoints.access, activeUniverse: universes.lightspeedUniverseId,
  }).from(endpoints)
    .innerJoin(applications, eq(endpoints.applicationId, applications.id))
    .innerJoin(organization, eq(applications.organizationId, organization.id))
    .leftJoin(universes, and(eq(universes.lightspeedUniverseId, applications.universeId),
      eq(universes.organizationId, applications.organizationId), eq(universes.status, "active")))
    .where(and(eq(endpoints.origin, origin), eq(applications.enabled, true)));
  if (!row || row.universeId !== row.activeUniverse || row.endpointUniverse !== row.universeId) return status(404);
  const { applicationId, organizationId, universeId, environmentId, serviceId, access } = row;
  if (access !== "private" && access !== "public") return status(404);
  if (access === "public" && ctx.env.allowAnonymousApplications === false) return status(403);
  const binding = { applicationId, organizationId, universeId, environmentId, origin, access };
  if (serviceId !== null) {
    const service = approvedService(ctx, organizationId, universeId, serviceId);
    if (!service || environmentId !== null || (access === "public" && !service.allowPublic)) return status(404);
    return { ...binding, endpoint: service.origin, ticket: null };
  }
  if (!universeId || !environmentId) return status(404);

  const runtime = clientOptions(ctx.env, {});
  const url = new URL(runtime.endpoint);
  url.pathname = `${url.pathname.replace(/\/$/, "").replace(/\/api\/v1$/, "")}/api/v1/internal/application-route`;
  const response = await runtime.fetch(url, {
    method: "POST", headers: { ...runtime.headers, "content-type": "application/json" },
    body: JSON.stringify({ origin }), signal: AbortSignal.timeout(5000),
  });
  if (!response.ok) {
    await response.body?.cancel();
    return new Response(null, { status: response.status === 404 ? 404 : 503 });
  }
  const route = resolved.parse(await response.json());
  // The runtime resolves the exact origin in the POST body. Never adopt a
  // different binding or a less restrictive access mode from its response.
  if ((route.origin !== undefined && route.origin !== origin) || route.universeId !== universeId ||
      route.environmentId !== environmentId || route.access !== (access === "private" ? "universe" : "public")) return status(404);
  return { ...binding, endpoint: route.endpoint, ticket: route.ticket };
}

function bound(target: Target) {
  return and(eq(grants.applicationId, target.applicationId), eq(grants.organizationId, target.organizationId),
    eq(grants.origin, target.origin),
    target.universeId === null ? isNull(grants.universeId) : eq(grants.universeId, target.universeId),
    target.environmentId === null ? isNull(grants.environmentId) : eq(grants.environmentId, target.environmentId));
}

async function accessTo(ctx: AppContext, auth: AuthContext, target: Target) {
  if (target.universeId === null) {
    const org = await organizationForPrincipal(ctx, auth, target.organizationId);
    // Deployment administration alone confers no membership in the organization.
    return org?.held ? { universe: null } : null;
  }
  const access = await universeForPrincipal(ctx, auth, target.universeId);
  if (!access || access.universe.organizationId !== target.organizationId ||
      access.universe.lightspeedUniverseId !== target.universeId || access.universe.status !== "active" ||
      !access.actions.has("useResource")) return null;
  return { universe: { id: target.universeId, role: access.role } };
}

/** The request path to return to after sign-in, or `/` unless it is a plain
 * local path on this origin. */
export function localReturnPath(path: string): string {
  if (path.length > 2048 || !path.startsWith("/") || path.startsWith("//") || /[\\#]/.test(path) ||
      !/^[\x21-\x7e]+$/.test(path)) return "/";
  const url = URL.parse(path, "https://ingress.invalid");
  return url?.origin === "https://ingress.invalid" && !url.pathname.startsWith("//") &&
    url.pathname !== INGRESS_CALLBACK_PATH ? path : "/";
}

/** The one value of a cookie, or null when absent, empty or repeated. */
function uniqueCookie(headers: Headers, name: string): string | null {
  const values = (headers.get("cookie") ?? "").split(";").flatMap(pair => {
    const at = pair.indexOf("=");
    return at >= 0 && pair.slice(0, at).trim() === name ? [pair.slice(at + 1).trim()] : [];
  });
  return values.length === 1 && values[0] ? values[0] : null;
}

function cookie(name: string, value: string, seconds: number) {
  return `${name}=${value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=${seconds}`;
}

function redirect(location: string, cookies: string[]) {
  const headers = new Headers({ location });
  for (const value of cookies) headers.append("set-cookie", value);
  return new Response(null, { status: 303, headers });
}

/** A Platform key from `Authorization`, null without the header, or
 * "invalid" for any other credential: never fall back to a cookie. */
function apiKey(headers: Headers): string | null | "invalid" {
  const value = headers.get("authorization");
  if (value === null) return null;
  // Repeated headers arrive joined by commas, which no key contains.
  const match = /^Bearer ([^ ]+)$/i.exec(value);
  const key = match?.[1];
  return key && (key.startsWith(PERSONAL_KEY_PREFIX) || key.startsWith(SERVICE_USER_KEY_PREFIX)) &&
    key.length >= 5 && key.length <= 1024 && urlSafe(key) ? key : "invalid";
}

// A separate, deterministic signing key across replicas. RFC 8410 PKCS#8
// wraps the 32-byte Ed25519 seed for Node crypto.
const signers = new WeakMap<AppContext["env"], ReturnType<typeof createSigner>>();
function ingressSigner(ctx: AppContext) {
  let signer = signers.get(ctx.env);
  if (!signer) signers.set(ctx.env, signer = createSigner(ctx));
  return signer;
}

function createSigner(ctx: AppContext) {
  const issuer = new URL(ctx.env.baseUrl).origin;
  const seed = hkdfSync("sha256", ctx.env.authSecret, issuer, "lightspeed:ingress-identity:v1", 32);
  const key = createPrivateKey({ format: "der", type: "pkcs8", key: Buffer.concat([
    Buffer.from("302e020100300506032b657004220420", "hex"), Buffer.from(seed),
  ]) });
  const jwk = createPublicKey(key).export({ format: "jwk" });
  const kid = digest(jwk.x!);
  return {
    jwks: { keys: [{ ...jwk, kid, use: "sig", alg: "EdDSA" }] },
    sign: (target: Target, { principal, universe }: Identity) =>
      new SignJWT({ principal, universe, applicationId: target.applicationId, organizationId: target.organizationId, environmentId: target.environmentId })
        .setProtectedHeader({ alg: "EdDSA", typ: "lightspeed-ingress+jwt", kid })
        .setIssuer(issuer).setAudience(target.origin).setSubject(`${principal.kind}:${principal.id}`)
        .setIssuedAt().setExpirationTime("30s").setJti(issue()).sign(key),
  };
}

/** The Platform-origin half: sign-in for a pending login, and the public
 * keys that verify assertions. Mounted under `/api/ingress`. */
export function ingressRoutes(ctx: AppContext) {
  const app = new Hono();
  app.use("*", async (c, next) => {
    c.header("Cache-Control", "no-store");
    c.header("Referrer-Policy", "no-referrer");
    c.header("Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'");
    await next();
  });
  app.get("/jwks.json", c => c.json(ingressSigner(ctx).jwks));

  app.get("/login/:ticket", async c => {
    const challenge = ticket.safeParse(c.req.param("ticket"));
    if (!challenge.success || c.req.header("authorization")) return c.body(null, 400);
    const [grant] = await ctx.db.select().from(grants).where(valid("login", challenge.data));
    if (!grant) return c.text("This link has expired. Open the application again.", 410);
    const admission = await authenticateRequest(ctx, c.req.raw);
    if (!admission?.session || admission.auth.credential.kind !== "session") {
      const params = new URLSearchParams({ returnTo: `${LOGIN_PATH}${challenge.data}`, auto: "1" });
      return c.redirect(`/app/login?${params}`, 303);
    }
    const route = await resolveRoute(ctx, grant.origin);
    if (route instanceof Response || route.access !== "private" || !await accessTo(ctx, admission.auth, route)) {
      return c.body(null, 403);
    }
    const code = issue();
    const [issued] = await ctx.db.update(grants).set({ digest: digest(code), stage: "code",
      sessionId: admission.session.session.id, expiresAt: expires(CODE_SECONDS) })
      .where(and(valid("login", challenge.data), bound(route))).returning({ origin: grants.origin });
    if (!issued) return c.body(null, 410);
    return c.redirect(`${issued.origin}${INGRESS_CALLBACK_PATH}?code=${code}`, 303);
  });
  return app;
}

/** Decides each request to an application route. Public routes forward
 * without identity. Private routes need a browser ingress session or a
 * Platform API key and a current role in the publication scope.
 * The gateway applies response headers and never passes a body. */
export function ingressGateway(ctx: AppContext) {
  const platformOrigin = new URL(ctx.env.baseUrl).origin;

  async function start(target: Target, url: URL): Promise<Response> {
    const nonce = issue();
    const challenge = issue();
    await ctx.db.delete(grants).where(lte(grants.expiresAt, new Date()));
    await ctx.db.insert(grants).values({ ...target, stage: "login", digest: digest(challenge),
      nonceDigest: digest(nonce), returnPath: localReturnPath(url.pathname + url.search),
      expiresAt: expires(LOGIN_SECONDS) });
    return redirect(new URL(`${LOGIN_PATH}${challenge}`, platformOrigin).href,
      [cookie(INGRESS_NONCE_COOKIE, nonce, LOGIN_SECONDS)]);
  }

  async function exchange(target: Target, url: URL, headers: Headers): Promise<Response> {
    const code = url.search.startsWith("?code=") ? url.search.slice("?code=".length) : "";
    if (!ticket.safeParse(code).success) return status(400);
    const nonce = uniqueCookie(headers, INGRESS_NONCE_COOKIE);
    if (!nonce || !ticket.safeParse(nonce).success) return status(401);
    const auth = await browserAuth(target, code, nonce);
    if (!auth) return status(401);
    if (!await accessTo(ctx, auth, target)) return status(403);
    const session = issue();
    // The deep link belongs to the sign-in only; a session is bound to the
    // route, not to a path.
    const returnPath = await ctx.db.transaction(async tx => {
      const [grant] = await tx.delete(grants)
        .where(and(valid("code", code), bound(target), eq(grants.nonceDigest, digest(nonce))))
        .returning();
      if (!grant) return null;
      await tx.insert(grants).values({ ...grant, stage: "session", digest: digest(session),
        expiresAt: expires(SESSION_SECONDS), returnPath: null });
      return grant.returnPath ?? "/";
    });
    if (returnPath === null) return status(401);
    return redirect(localReturnPath(returnPath), [
      cookie(INGRESS_NONCE_COOKIE, "", 0),
      cookie(INGRESS_SESSION_COOKIE, session, SESSION_SECONDS),
    ]);
  }

  async function browserAuth(target: Target, handle: string, nonce?: string): Promise<AuthContext | null> {
    // Recheck the exact route binding and the person's current session.
    const [row] = await ctx.db.select({ user: schema.user, session: schema.session }).from(grants)
      .innerJoin(schema.session, eq(grants.sessionId, schema.session.id))
      .innerJoin(schema.user, eq(schema.session.userId, schema.user.id))
      .where(and(valid(nonce ? "code" : "session", handle), bound(target),
        nonce ? eq(grants.nonceDigest, digest(nonce)) : undefined));
    if (!row || row.session.sessionKind !== "browser" || !sessionAllowed(row, ctx.env) ||
        !principalAllowed(row.user, ctx.env)) return null;
    const { user, session } = row;
    return {
      principal: { kind: "user", id: user.id, user, platformAdmin: hasPlatformAdminRole(user) },
      actorId: user.id, credential: { kind: "session", id: session.id, restrictions: {} },
    };
  }

  async function keyAuth(key: string): Promise<AuthContext | null> {
    // Only the key: no cookies or other headers of the visit.
    const admission = await authenticateRequest(ctx, new Request(ctx.env.baseUrl, {
      headers: { authorization: `Bearer ${key}` },
    }));
    return admission && ["personalKey", "serviceUserKey"].includes(admission.auth.credential.kind) ? admission.auth : null;
  }

  /** The visitor's identity, or the status that refuses it. */
  async function authorize(target: Target, headers: Headers, key: string | null): Promise<Identity | 401 | 403 | 429> {
    try {
      let auth: AuthContext | null;
      if (key) auth = await keyAuth(key);
      else {
        const handle = uniqueCookie(headers, INGRESS_SESSION_COOKIE);
        auth = handle && ticket.safeParse(handle).success ? await browserAuth(target, handle) : null;
      }
      if (!auth) return 401;
      const access = await accessTo(ctx, auth, target);
      if (!access) return 403;
      // Even a GET can change data in a guest application.
      enforceRestrictions(auth, { operation: APPLICATION_ACCESS_OPERATION, write: true,
        organizationId: target.organizationId, universeId: target.universeId ?? undefined });
      const { kind, id, name } = principalIdentity(auth.principal);
      if (kind !== "user" && kind !== "serviceUser") return 403;
      return {
        principal: { kind, id, name },
        applicationId: target.applicationId, organizationId: target.organizationId, universe: access.universe,
        ...(kind === "user" ? { user: { id, name } } : {}),
      };
    } catch (error) {
      if (error instanceof HTTPException && [401, 403, 429].includes(error.status)) {
        return error.status as 401 | 403 | 429;
      }
      throw error;
    }
  }

  return async function admit(request: Request, route: ApplicationRoute, upgrade: boolean): Promise<IngressDecision> {
    if (route.access === "public") return { assertion: null };
    // Fail closed on a route that could not be an application origin.
    const routeOrigin = URL.parse(route.origin);
    if (route.access !== "private" || routeOrigin?.protocol !== "https:" || routeOrigin.origin !== route.origin ||
        route.origin === platformOrigin) return status(403);
    const target: Target = { applicationId: route.applicationId, organizationId: route.organizationId,
      universeId: route.universeId, environmentId: route.environmentId, origin: route.origin };
    const { headers, method } = request;
    const url = new URL(request.url);
    // A guest service worker could otherwise take control of the callback
    // and identity endpoints, even after access is withdrawn.
    if (headers.has("service-worker") || headers.get("sec-fetch-dest") === "serviceworker") return status(403);
    const key = apiKey(headers);
    if (key === "invalid") return status(401);
    const get = method === "GET" && !upgrade;
    if (url.pathname === INGRESS_CALLBACK_PATH) {
      if (key) return status(401);
      if (!get) return status(405);
      return exchange(target, url, headers);
    }
    const me = url.pathname === INGRESS_IDENTITY_PATH;
    if (me && !get) return status(405);
    const navigation = !key && get && !me && headers.get("sec-fetch-mode") === "navigate" &&
      headers.get("sec-fetch-dest") === "document";
    // SameSite cookies also accompany requests from sibling application origins.
    const origin = headers.get("origin");
    const sameOrigin = origin !== null
      ? origin === route.origin
      : key !== null || (!upgrade && (method === "GET" || method === "HEAD"));
    const sites = headers.get("sec-fetch-site")?.split(",").map(site => site.trim()) ?? [];
    if (!sameOrigin || (!navigation && sites.some(site => site !== "same-origin" && site !== "none"))) return status(403);
    const identity = await authorize(target, headers, key);
    if (identity === 401 && navigation) return start(target, url);
    if (typeof identity === "number") return status(identity);
    if (me) return Response.json(identity);
    return { assertion: await ingressSigner(ctx).sign(target, identity) };
  };
}
