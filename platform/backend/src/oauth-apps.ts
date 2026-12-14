// "Sign in with Lightspeed": organization apps that act as the signed-in person.
//
// Better Auth's OAuth provider runs the protocol (authorization code with
// PKCE, token, refresh, userinfo, OpenID Connect discovery). Lightspeed keeps
// three decisions to itself:
//
// - Which clients exist. Only an Organization Admin registers one, here, and
//   the plugin's own registration and client management endpoints are never
//   served.
// - Who may authorize one. Only a person who holds a role in the app's
//   organization, checked when the authorization code is issued.
// - What a token reaches. Every request re-reads the app, the person and their
//   grant, so disabling the app, narrowing it, removing the person or signing
//   them out everywhere takes effect on the next request.
import { and, eq, inArray, sql } from "drizzle-orm";
import { APIError } from "better-auth/api";
import { getOAuthProviderState, type oauthProvider } from "@better-auth/oauth-provider";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import { ORGANIZATION_ROLES, organizationRoleSchema, type OAuthAppCreate, type OAuthAppPut, type OAuthAppUpdate, type OAuthAppView } from "@lightspeed-ai/platform-shared";
import { HTTPException } from "hono/http-exception";
import type { ServerEnv } from "./env.js";
import type { AppContext } from "./context.js";
import type { AuthContext } from "./auth-context.js";
import { requireCredentialManagement } from "./auth-context.js";
import { principalAllowed } from "./auth-access.js";
import { declaredPrincipalRole, requireOrganizationAction } from "./organization-access.js";
import { auditAsSubject, auditIdentity } from "./identity-audit.js";

/** Access tokens start with this prefix, so admission can tell them from
 * API keys and CLI sessions without a lookup. */
export const OAUTH_ACCESS_TOKEN_PREFIX = "lso_";
export const OAUTH_REFRESH_TOKEN_PREFIX = "lsr_";
export const OAUTH_CLIENT_SECRET_PREFIX = "lsc_";
export const OAUTH_APP_SCOPES = ["openid", "profile", "email", "offline_access"] as const;
const ACCESS_TOKEN_SECONDS = 3600;
const REFRESH_TOKEN_SECONDS = 14 * 86400;

type OAuthProviderOptions = Parameters<typeof oauthProvider>[0];

/** The provider's configuration. Everything the plugin would otherwise let a
 * signed-in person do to clients is refused; Platform routes own that. */
export function oauthProviderOptions(db: Db, env: ServerEnv): OAuthProviderOptions {
  const loginPage = `${new URL(env.baseUrl).pathname.replace(/\/$/, "")}/app/login`;
  return {
    loginPage,
    // Consent is the Organization Admin's registration: clients skip the
    // consent screen, and the auth wrapper removes `prompt=consent`.
    consentPage: loginPage,
    scopes: [...OAUTH_APP_SCOPES],
    grantTypes: ["authorization_code", "refresh_token"],
    allowDynamicClientRegistration: false,
    allowUnauthenticatedClientRegistration: false,
    clientPrivileges: () => false,
    accessTokenExpiresIn: ACCESS_TOKEN_SECONDS,
    refreshTokenExpiresIn: REFRESH_TOKEN_SECONDS,
    storeClientSecret: "hashed",
    storeTokens: "hashed",
    prefix: { opaqueAccessToken: OAUTH_ACCESS_TOKEN_PREFIX, refreshToken: OAUTH_REFRESH_TOKEN_PREFIX, clientSecret: OAUTH_CLIENT_SECRET_PREFIX },
    postLogin: {
      // Never redirects; the hook below is the gate.
      page: loginPage,
      shouldRedirect: () => false,
      // Runs every time the provider is about to issue an authorization code,
      // including when it resumes after sign-in, and before the consent check.
      consentReferenceId: async ({ user }) => {
        const state = await getOAuthProviderState();
        const query = new URLSearchParams(state?.query ?? "");
        const clientId = query.get("client_id");
        const denied = (description: string) => {
          const redirect = query.get("redirect_uri");
          // The provider has matched redirect_uri against the client's
          // registered URIs before calling this hook.
          if (!redirect) return new APIError("FORBIDDEN", { error: "access_denied", error_description: description });
          const target = new URL(redirect);
          target.searchParams.set("error", "access_denied");
          target.searchParams.set("error_description", description);
          const stateParam = query.get("state");
          if (stateParam) target.searchParams.set("state", stateParam);
          target.searchParams.set("iss", issuer(env));
          return new APIError("FOUND", undefined, { Location: target.href });
        };
        if (!clientId || !user?.id) throw denied("Sign-in could not be completed");
        const organizationId = await recordGrant(db, env, clientId, user.id);
        if (!organizationId) {
          await auditIdentity(db, { actorId: user.id, action: "app.authorize", targetId: clientId, outcome: "denied" });
          throw denied("You do not have access to this app's organization");
        }
        return organizationId;
      },
    },
    advertisedMetadata: { scopes_supported: [...OAUTH_APP_SCOPES] },
  };
}

export function issuer(env: ServerEnv): string {
  return `${env.baseUrl.replace(/\/$/, "")}/api/auth`;
}

/** The role the person holds in the organization themselves, by membership
 * or the organization's membership policy. Deployment administration does
 * not count: an app reaches only people who belong to its organization. */
async function heldRole(db: Pick<Db, "select">, user: typeof schema.user.$inferSelect, organizationId: string) {
  const [organization] = await db.select().from(schema.organization).where(eq(schema.organization.id, organizationId)).limit(1);
  if (!organization) return undefined;
  const [membership] = await db.select().from(schema.member).where(and(eq(schema.member.organizationId, organizationId), eq(schema.member.userId, user.id))).limit(1);
  return declaredPrincipalRole(organization.membershipPolicy, user, ORGANIZATION_ROLES, organizationRoleSchema.safeParse(membership?.role).data);
}

/** Admit the person to the app and remember their access version; returns
 * the app's organization, or null when the person may not use the app. */
async function recordGrant(db: Db, env: ServerEnv, clientId: string, userId: string): Promise<string | null> {
  const [row] = await db.select({ app: schema.oauthApps, disabled: schema.oauthClient.disabled }).from(schema.oauthApps)
    .innerJoin(schema.oauthClient, eq(schema.oauthClient.clientId, schema.oauthApps.clientId))
    .where(eq(schema.oauthApps.clientId, clientId)).limit(1);
  if (!row || row.disabled) return null;
  const [user] = await db.select().from(schema.user).where(eq(schema.user.id, userId)).limit(1);
  if (!user || !principalAllowed(user, env) || !await heldRole(db, user, row.app.organizationId)) return null;
  const [previous] = await db.select().from(schema.oauthAppGrants).where(and(eq(schema.oauthAppGrants.clientId, clientId), eq(schema.oauthAppGrants.userId, userId))).limit(1);
  // Tokens issued before the person's access changed stay dead: a new
  // authorization must not revive them.
  if (previous && previous.accessVersion !== user.accessVersion) await revokePersonTokens(db, clientId, userId);
  await db.insert(schema.oauthAppGrants).values({ clientId, userId, accessVersion: user.accessVersion })
    .onConflictDoUpdate({ target: [schema.oauthAppGrants.clientId, schema.oauthAppGrants.userId], set: { accessVersion: user.accessVersion, updatedAt: new Date() } });
  return row.app.organizationId;
}

/** The hash the provider stores for a token or secret: unpadded base64url
 * SHA-256 of the value without its prefix. */
export async function oauthHash(value: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));
  return Buffer.from(digest).toString("base64url");
}

async function revokePersonTokens(db: Pick<Db, "delete">, clientId: string, userId: string) {
  await db.delete(schema.oauthAccessToken).where(and(eq(schema.oauthAccessToken.clientId, clientId), eq(schema.oauthAccessToken.userId, userId)));
  await db.delete(schema.oauthRefreshToken).where(and(eq(schema.oauthRefreshToken.clientId, clientId), eq(schema.oauthRefreshToken.userId, userId)));
}

/** Whether the person may still use the app: the app exists and is enabled,
 * the person is allowed, belongs to its organization and holds a grant made
 * at their current access version. */
async function currentGrant(db: Db, env: ServerEnv, clientId: string, userId: string, now = new Date()) {
  const [row] = await db.select({ app: schema.oauthApps, client: schema.oauthClient, grant: schema.oauthAppGrants }).from(schema.oauthApps)
    .innerJoin(schema.oauthClient, eq(schema.oauthClient.clientId, schema.oauthApps.clientId))
    .innerJoin(schema.oauthAppGrants, and(eq(schema.oauthAppGrants.clientId, schema.oauthApps.clientId), eq(schema.oauthAppGrants.userId, userId)))
    .where(eq(schema.oauthApps.clientId, clientId)).limit(1);
  if (!row || row.client.disabled) return null;
  const [user] = await db.select().from(schema.user).where(eq(schema.user.id, userId)).limit(1);
  if (!user || !principalAllowed(user, env, now.getTime()) || user.accessVersion !== row.grant.accessVersion) return null;
  if (!await heldRole(db, user, row.app.organizationId)) return null;
  return { app: row.app, user };
}

/** The token endpoint applies the same admission as the API before the
 * provider redeems a code or a refresh token, so a person who lost access
 * gets no new tokens, and no new ID token either. Unknown codes and tokens
 * are left to the provider to refuse. */
export async function tokenRequestAllowed(db: Db, env: ServerEnv, form: URLSearchParams): Promise<boolean> {
  const grantType = form.get("grant_type");
  if (grantType === "refresh_token") {
    const secret = form.get("refresh_token") ?? "";
    if (!secret.startsWith(OAUTH_REFRESH_TOKEN_PREFIX)) return true;
    const [token] = await db.select({ clientId: schema.oauthRefreshToken.clientId, userId: schema.oauthRefreshToken.userId }).from(schema.oauthRefreshToken)
      .where(eq(schema.oauthRefreshToken.token, await oauthHash(secret.slice(OAUTH_REFRESH_TOKEN_PREFIX.length)))).limit(1);
    return !token || !!await currentGrant(db, env, token.clientId, token.userId);
  }
  if (grantType === "authorization_code") {
    const code = form.get("code");
    if (!code) return true;
    const [verification] = await db.select({ value: schema.verification.value }).from(schema.verification)
      .where(eq(schema.verification.identifier, await oauthHash(code))).limit(1);
    if (!verification) return true;
    let value: { type?: unknown; userId?: unknown; query?: unknown };
    try { value = JSON.parse(verification.value); } catch { return false; }
    if (value.type !== "authorization_code") return true;
    const clientId = typeof value.query === "string" ? new URLSearchParams(value.query).get("client_id")
      : typeof value.query === "object" && value.query !== null ? (value.query as Record<string, unknown>).client_id : undefined;
    return typeof clientId === "string" && typeof value.userId === "string" && !!await currentGrant(db, env, clientId, value.userId);
  }
  return true;
}

export interface VerifiedAppToken { auth: AuthContext; user: typeof schema.user.$inferSelect }

/** Admit an app access token. The token acts as its person, restricted to
 * the app's organization and universe scope; its person must still be
 * allowed, belong to the organization and hold a current grant. */
export async function verifyAppAccessToken(db: Db, env: ServerEnv, secret: string, now = new Date()): Promise<VerifiedAppToken | null> {
  if (!secret.startsWith(OAUTH_ACCESS_TOKEN_PREFIX) || secret.length > 512) return null;
  const hash = await oauthHash(secret.slice(OAUTH_ACCESS_TOKEN_PREFIX.length));
  const [token] = await db.select().from(schema.oauthAccessToken).where(eq(schema.oauthAccessToken.token, hash)).limit(1);
  if (!token || token.revoked || !token.expiresAt || token.expiresAt <= now || !token.userId) return null;
  const current = await currentGrant(db, env, token.clientId, token.userId, now);
  // Tokens carry the organization they were issued for; an app never moves.
  if (!current || token.referenceId !== current.app.organizationId) return null;
  const { app, user } = current;
  const universeIds = app.universeScope === "selected" ? app.universeIds : undefined;
  return { user, auth: {
    // Never a Platform Admin through an app: deployment authority stays with
    // the person's own sessions.
    principal: { kind: "user", id: user.id, user, platformAdmin: false },
    actorId: user.id,
    credential: { kind: "oauthApp", id: app.clientId, restrictions: {
      organizationIds: [app.organizationId], allowUniverseCreation: false, ...(universeIds ? { universeIds } : {}),
    } },
  } };
}

// ---------------------------------------------------------------------------
// Organization app registration.

const SECRET_ALPHABET = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
function randomToken(length: number): string {
  const out: string[] = [];
  // Rejection sampling keeps every character equally likely.
  while (out.length < length) {
    for (const byte of crypto.getRandomValues(new Uint8Array(length * 2))) {
      if (byte < 248 && out.length < length) out.push(SECRET_ALPHABET[byte % 62]!);
    }
  }
  return out.join("");
}

/** Redirect URIs are compared exactly. Only https, or http on a loopback
 * host for local development; never a fragment or credentials. */
export function redirectUriProblem(value: string): string | null {
  let url: URL;
  try { url = new URL(value); } catch { return "is not a URL"; }
  if (url.hash || value.includes("#")) return "must not contain a fragment";
  if (url.username || url.password) return "must not contain credentials";
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) return "must use https (or http on localhost)";
  return null;
}

async function organizationUniverses(db: Pick<Db, "select">, organizationId: string, ids: string[]): Promise<string[]> {
  if (!ids.length) return [];
  const rows = await db.select({ id: schema.universes.lightspeedUniverseId }).from(schema.universes)
    .where(and(eq(schema.universes.organizationId, organizationId), inArray(schema.universes.lightspeedUniverseId, ids)));
  return rows.map(row => row.id);
}

type AppRow = { app: typeof schema.oauthApps.$inferSelect; client: typeof schema.oauthClient.$inferSelect };
function view({ app, client }: AppRow): OAuthAppView {
  return {
    handle: client.softwareId ?? undefined,
    clientId: app.clientId, name: client.name ?? app.clientId, organizationId: app.organizationId,
    redirectUris: client.redirectUris, enabled: !client.disabled,
    universes: app.universeScope === "organization" ? { kind: "organization" } : { kind: "selected", universeIds: app.universeIds },
    tokenEndpointAuthMethod: client.tokenEndpointAuthMethod === "client_secret_post" ? "client_secret_post" : "client_secret_basic",
    createdBy: app.createdBy, createdAt: app.createdAt.toISOString(), updatedAt: app.updatedAt.toISOString(),
  };
}

async function readApp(db: Pick<Db, "select">, organizationId: string, clientId: string): Promise<AppRow> {
  const [row] = await db.select({ app: schema.oauthApps, client: schema.oauthClient }).from(schema.oauthApps)
    .innerJoin(schema.oauthClient, eq(schema.oauthClient.clientId, schema.oauthApps.clientId))
    .where(and(eq(schema.oauthApps.clientId, clientId), eq(schema.oauthApps.organizationId, organizationId))).limit(1);
  if (!row) throw new HTTPException(404, { message: "App not found" });
  return row;
}

/** Human sessions and organization service identities can manage registrations. */
async function requireAppManagement(ctx: AppContext, auth: AuthContext, organizationId: string) {
  if (auth.principal.kind !== "serviceUser") requireCredentialManagement(auth);
  await requireOrganizationAction(ctx, auth, organizationId, "manageServiceUsers");
}

async function validatedScope(db: Pick<Db, "select">, organizationId: string, universes: OAuthAppCreate["universes"]) {
  if (universes.kind === "organization") return { universeScope: "organization" as const, universeIds: [] };
  const ids = [...new Set(universes.universeIds)];
  const found = await organizationUniverses(db, organizationId, ids);
  if (found.length !== ids.length) throw new HTTPException(400, { message: "Every selected universe must belong to the organization" });
  return { universeScope: "selected" as const, universeIds: ids.sort() };
}

function checkRedirects(uris: string[]) {
  for (const uri of uris) {
    const problem = redirectUriProblem(uri);
    if (problem) throw new HTTPException(400, { message: `Redirect URI ${uri} ${problem}` });
  }
}

/** Remove every token, consent and grant the app holds, so each person must
 * authorize it again. */
async function revokeAppAuthorizations(tx: Pick<Db, "delete">, clientId: string) {
  await tx.delete(schema.oauthAccessToken).where(eq(schema.oauthAccessToken.clientId, clientId));
  await tx.delete(schema.oauthRefreshToken).where(eq(schema.oauthRefreshToken.clientId, clientId));
  await tx.delete(schema.oauthConsent).where(eq(schema.oauthConsent.clientId, clientId));
  await tx.delete(schema.oauthAppGrants).where(eq(schema.oauthAppGrants.clientId, clientId));
}

export async function listOAuthApps(ctx: AppContext, auth: AuthContext, organizationId: string) {
  await requireAppManagement(ctx, auth, organizationId);
  const rows = await ctx.db.select({ app: schema.oauthApps, client: schema.oauthClient }).from(schema.oauthApps)
    .innerJoin(schema.oauthClient, eq(schema.oauthClient.clientId, schema.oauthApps.clientId))
    .where(eq(schema.oauthApps.organizationId, organizationId)).orderBy(schema.oauthApps.createdAt);
  return { apps: rows.map(view) };
}

export async function readOAuthApp(ctx: AppContext, auth: AuthContext, organizationId: string, clientId: string) {
  await requireAppManagement(ctx, auth, organizationId);
  return { app: view(await readApp(ctx.db, organizationId, clientId)) };
}

type AppScope = Awaited<ReturnType<typeof validatedScope>>;

// Serialize capability changes with publish, unpublish and environment retirement.
async function lockApplication(tx: Pick<Db, "select">, organizationId: string, applicationId: string) {
  const [application] = await tx.select().from(schema.applications)
    .where(and(eq(schema.applications.id, applicationId), eq(schema.applications.organizationId, organizationId))).for("update");
  if (!application) throw new HTTPException(404, { message: "Application not found" });
  return application;
}

function checkApplicationScope(universeId: string | null, scope: AppScope) {
  if (universeId && (scope.universeScope !== "selected" || scope.universeIds.some(id => id !== universeId))) {
    throw new HTTPException(400, { message: "OAuth access must stay within the application's universe" });
  }
}

async function insertApp(tx: Pick<Db, "insert">, auth: AuthContext, organizationId: string, input: OAuthAppCreate,
  scope: AppScope, hash: string, { enabled, handle, applicationId: existingId }: { enabled: boolean; handle?: string; applicationId?: string }) {
  const applicationId = existingId ?? crypto.randomUUID();
  if (!existingId) {
    await tx.insert(schema.applications).values({ id: applicationId, organizationId, name: input.name, enabled, createdBy: auth.actorId });
  }
  const clientId = `lsapp_${randomToken(32)}`;
  const now = new Date();
  await tx.insert(schema.oauthClient).values({
    id: crypto.randomUUID(), clientId, softwareId: handle, clientSecret: hash, name: input.name,
    redirectUris: [...new Set(input.redirectUris)], disabled: !enabled, skipConsent: true, enableEndSession: false,
    scopes: [...OAUTH_APP_SCOPES], grantTypes: ["authorization_code", "refresh_token"], responseTypes: ["code"],
    tokenEndpointAuthMethod: input.tokenEndpointAuthMethod ?? "client_secret_basic", applicationType: "web",
    requirePKCE: true, subjectType: "public", userId: auth.principal.kind === "user" ? auth.principal.id : null, referenceId: organizationId, createdAt: now, updatedAt: now,
  });
  await tx.insert(schema.oauthApps).values({ applicationId, clientId, organizationId, ...scope, createdBy: auth.actorId });
  await auditAsSubject(tx, auth, { action: "app.create", targetId: clientId,
    details: { organizationId, applicationId, universeScope: scope.universeScope } });
  return clientId;
}

export async function createOAuthApp(ctx: AppContext, auth: AuthContext, organizationId: string, input: OAuthAppCreate, applicationId?: string) {
  await requireAppManagement(ctx, auth, organizationId);
  checkRedirects(input.redirectUris);
  const scope = await validatedScope(ctx.db, organizationId, input.universes);
  const secret = randomToken(48);
  const hash = await oauthHash(secret);
  const clientId = await ctx.db.transaction(async tx => {
    if (!applicationId) return insertApp(tx, auth, organizationId, input, scope, hash, { enabled: true });
    const application = await lockApplication(tx, organizationId, applicationId);
    checkApplicationScope(application.universeId, scope);
    const [existing] = await tx.select({ clientId: schema.oauthApps.clientId }).from(schema.oauthApps)
      .where(eq(schema.oauthApps.applicationId, applicationId));
    if (existing) throw new HTTPException(409, { message: "Application already has OAuth enabled" });
    await tx.update(schema.applications).set({ name: input.name, updatedAt: new Date() }).where(eq(schema.applications.id, applicationId));
    return insertApp(tx, auth, organizationId, input, scope, hash, { enabled: application.enabled, applicationId });
  });
  return { app: view(await readApp(ctx.db, organizationId, clientId)), clientSecret: `${OAUTH_CLIENT_SECRET_PREFIX}${secret}` };
}

/** Whether `next` reaches a universe `current` does not. Narrowing applies
 * on the next request; widening asks every person to authorize again. */
function widens(current: typeof schema.oauthApps.$inferSelect, next: { universeScope: "selected" | "organization"; universeIds: string[] }) {
  if (current.universeScope === "organization") return false;
  if (next.universeScope === "organization") return true;
  return next.universeIds.some(id => !current.universeIds.includes(id));
}

async function updateApp(tx: Pick<Db, "select" | "insert" | "update" | "delete">, auth: AuthContext, current: AppRow, input: OAuthAppUpdate, scope?: AppScope) {
  const { clientId, organizationId, applicationId } = current.app;
  const application = await lockApplication(tx, organizationId, applicationId);
  if (scope) checkApplicationScope(application.universeId, scope);
  await tx.update(schema.applications).set({ name: input.name, enabled: input.enabled, updatedAt: new Date() })
    .where(eq(schema.applications.id, applicationId));
  if (input.enabled === false) await tx.delete(schema.ingressGrants).where(eq(schema.ingressGrants.applicationId, applicationId));
  const redirectsAdded = !!input.redirectUris?.some(uri => !current.client.redirectUris.includes(uri));
  const widened = (scope ? widens(current.app, scope) : false) || redirectsAdded;
  await tx.update(schema.oauthClient).set({
    ...(input.name !== undefined ? { name: input.name } : {}),
    ...(input.redirectUris ? { redirectUris: [...new Set(input.redirectUris)] } : {}),
    ...(input.enabled !== undefined ? { disabled: !input.enabled } : {}),
    ...(input.tokenEndpointAuthMethod ? { tokenEndpointAuthMethod: input.tokenEndpointAuthMethod } : {}),
    updatedAt: new Date(),
  }).where(eq(schema.oauthClient.clientId, clientId));
  if (scope) await tx.update(schema.oauthApps).set({ ...scope, updatedAt: new Date() }).where(eq(schema.oauthApps.clientId, clientId));
  else await tx.update(schema.oauthApps).set({ updatedAt: sql`now()` }).where(eq(schema.oauthApps.clientId, clientId));
  if (widened || input.enabled === false) await revokeAppAuthorizations(tx, clientId);
  await auditAsSubject(tx, auth, { action: "app.update", targetId: clientId, details: {
    organizationId, reauthorizationRequired: widened,
    ...(input.enabled !== undefined ? { enabled: input.enabled } : {}), ...(scope ? { universeScope: scope.universeScope } : {}),
  } });
}

export async function updateOAuthApp(ctx: AppContext, auth: AuthContext, organizationId: string, clientId: string, input: OAuthAppUpdate) {
  await requireAppManagement(ctx, auth, organizationId);
  if (input.redirectUris) checkRedirects(input.redirectUris);
  const scope = input.universes ? await validatedScope(ctx.db, organizationId, input.universes) : undefined;
  await ctx.db.transaction(async (tx) => {
    await tx.select({ id: schema.oauthClient.id }).from(schema.oauthClient)
      .where(eq(schema.oauthClient.clientId, clientId)).for("update");
    const current = await readApp(tx, organizationId, clientId);
    await updateApp(tx, auth, current, input, scope);
  });
  return { app: view(await readApp(ctx.db, organizationId, clientId)) };
}

export async function rotateOAuthAppSecret(ctx: AppContext, auth: AuthContext, organizationId: string, clientId: string) {
  await requireAppManagement(ctx, auth, organizationId);
  await readApp(ctx.db, organizationId, clientId);
  const secret = randomToken(48);
  await ctx.db.transaction(async (tx) => {
    await tx.update(schema.oauthClient).set({ clientSecret: await oauthHash(secret), updatedAt: new Date() }).where(eq(schema.oauthClient.clientId, clientId));
    await auditAsSubject(tx, auth, { action: "app.rotate_secret", targetId: clientId, details: { organizationId } });
  });
  return { app: view(await readApp(ctx.db, organizationId, clientId)), clientSecret: `${OAUTH_CLIENT_SECRET_PREFIX}${secret}` };
}

export async function deleteOAuthApp(ctx: AppContext, auth: AuthContext, organizationId: string, clientId: string) {
  await requireAppManagement(ctx, auth, organizationId);
  await ctx.db.transaction(async (tx) => {
    await tx.select({ id: schema.oauthClient.id }).from(schema.oauthClient)
      .where(eq(schema.oauthClient.clientId, clientId)).for("update");
    const { app: { applicationId } } = await readApp(tx, organizationId, clientId);
    await lockApplication(tx, organizationId, applicationId);
    await revokeAppAuthorizations(tx, clientId);
    // The client cascades to the OAuth registration. Keep a hosted application.
    await tx.delete(schema.oauthClient).where(eq(schema.oauthClient.clientId, clientId));
    const [endpoint] = await tx.select({ id: schema.applicationEndpoints.id }).from(schema.applicationEndpoints)
      .where(eq(schema.applicationEndpoints.applicationId, applicationId));
    if (!endpoint) await tx.delete(schema.applications).where(eq(schema.applications.id, applicationId));
    await auditAsSubject(tx, auth, { action: "app.delete", targetId: clientId, details: { organizationId } });
  });
  return { deleted: true as const };
}

/** The OAuth software ID holds the managed handle within its organization.
 * Lock the organization so concurrent installs converge even on first creation. */
export async function putOAuthApp(ctx: AppContext, auth: AuthContext, input: OAuthAppPut) {
  const { organizationId, handle, dryRun, enabled = true, tokenEndpointAuthMethod = "client_secret_basic" } = input;
  await requireAppManagement(ctx, auth, organizationId);
  checkRedirects(input.redirectUris);
  const secret = input.clientSecret.slice(OAUTH_CLIENT_SECRET_PREFIX.length);
  const hash = await oauthHash(secret);
  return ctx.db.transaction(async tx => {
    await tx.select({ id: schema.organization.id }).from(schema.organization)
      .where(eq(schema.organization.id, organizationId)).for("update");
    const scope = await validatedScope(tx, organizationId, input.universes);
    const [current] = await tx.select().from(schema.oauthClient)
      .where(and(eq(schema.oauthClient.referenceId, organizationId), eq(schema.oauthClient.softwareId, handle))).for("update");
    if (!current) {
      const clientId = dryRun ? null : await insertApp(tx, auth, organizationId, input, scope, hash, { enabled, handle });
      return { clientId, action: "create" as const, updated: [], secretReplaced: false };
    }
    const clientId = current.clientId;
    const row = await readApp(tx, organizationId, clientId);
    const app = view(row);
    const redirects = [...new Set(input.redirectUris)];
    const updated: string[] = [];
    if (app.name !== input.name) updated.push("name");
    if (app.enabled !== enabled) updated.push("enabled");
    if (app.tokenEndpointAuthMethod !== tokenEndpointAuthMethod) updated.push("tokenEndpointAuthMethod");
    if (JSON.stringify([...app.redirectUris].sort()) !== JSON.stringify([...redirects].sort())) updated.push("redirectUris");
    if (app.universes.kind !== scope.universeScope ||
        (app.universes.kind === "selected" && JSON.stringify(app.universes.universeIds) !== JSON.stringify(scope.universeIds))) {
      updated.push("universes");
    }
    const secretReplaced = current.clientSecret !== hash;
    if (!dryRun && updated.length) await updateApp(tx, auth, row, { name: input.name, redirectUris: redirects, tokenEndpointAuthMethod, enabled }, scope);
    if (!dryRun && secretReplaced) {
      await tx.update(schema.oauthClient).set({ clientSecret: hash, updatedAt: new Date() }).where(eq(schema.oauthClient.clientId, clientId));
      await auditAsSubject(tx, auth, { action: "app.rotate_secret", targetId: clientId, details: { organizationId } });
    }
    return { clientId, updated, action: updated.length || secretReplaced ? "update" as const : "unchanged" as const, secretReplaced };
  });
}
