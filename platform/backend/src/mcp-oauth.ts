import { createHash, randomBytes } from "node:crypto";
import { Hono, type Context } from "hono";
import { and, eq, isNotNull, lt } from "drizzle-orm";
import { z } from "zod";
import {
  OAuthError,
  discoverAuthorizationServerMetadata,
  discoverOAuthProtectedResourceMetadata,
  discoverOAuthServerInfo,
  exchangeAuthorization,
  registerClient,
  selectClientAuthMethod,
  startAuthorization,
  type AuthorizationServerMetadata,
  type OAuthClientInformationFull,
  type OAuthClientMetadata,
  type OAuthTokens,
} from "@modelcontextprotocol/client";
import { LightspeedApiError, type CredentialCreateParams, type McpServerInput, type McpServerView } from "@lightspeed-ai/sdk";
import { schema } from "@lightspeed-ai/platform-db";
import type { McpOAuthSignInAuthorization } from "@lightspeed-ai/platform-db/schema";
import type { ApiVariables, AppContext } from "./context.js";
import type { ServerEnv } from "./env.js";
import { getAuth } from "./auth-context.js";
import { auditAsSubject } from "./identity-audit.js";
import { parseBody, withApiErrors } from "./http.js";
import { createOutboundFetch, OutboundRefused, type OutboundFetch } from "./outbound-fetch.js";
import { GateRefusal, universeClient, type UniverseClient } from "./runtime-client.js";
import { universeForPrincipal, universeForRequest } from "./routes/universes.js";

/// Where the authorization server returns the browser. Under `/api/ui` so the
/// browser session arrives with the top-level redirect.
export const MCP_OAUTH_CALLBACK_PATH = "/api/oauth/callback";
/// The client-id metadata document, served without authentication.
export const MCP_OAUTH_CLIENT_METADATA_PATH = "/api/oauth/client-metadata.json";

const SIGN_IN_TTL_MS = 10 * 60_000;
const DISCOVERY_TIMEOUT_MS = 5_000;
const ERROR_LIMIT = 300;

type SignInRow = typeof schema.mcpOAuthSignIns.$inferSelect;
type OAuthPolicy = Extract<McpServerView["authPolicy"], { type: "optionalOAuth" | "requiredOAuth" }>;
type ApiContext = Context<{ Variables: ApiVariables }>;

const discoverSchema = z.object({ serverUrl: z.string().trim().url() });
const startSchema = z.object({
  scopes: z.array(z.string().trim().min(1)).optional(),
  audience: z.string().trim().min(1).optional(),
});

/// A sign-in step that failed for a reason the user can act on.
class SignInFailure extends Error {
  constructor(readonly status: 400 | 403 | 404 | 409 | 502, message: string) { super(message); }
}

function platformUrl(env: ServerEnv, path: string): string {
  return `${env.baseUrl.replace(/\/+$/, "")}${path}`;
}

/// The Platform as an OAuth client: one public client, used both as a
/// client-id metadata document and as dynamic registration metadata.
export function mcpOAuthClientMetadata(env: ServerEnv): OAuthClientMetadata & { client_id: string } {
  return {
    client_id: platformUrl(env, MCP_OAUTH_CLIENT_METADATA_PATH),
    client_name: "Lightspeed",
    redirect_uris: [platformUrl(env, MCP_OAUTH_CALLBACK_PATH)],
    grant_types: ["authorization_code", "refresh_token"],
    response_types: ["code"],
    token_endpoint_auth_method: "none",
  };
}

/// MCP server sign-in, mounted under `/api/ui`. The Platform obtains the
/// tokens and hands the runtime a token-set credential; the runtime keeps
/// refreshing and delivering it. Every outbound request goes through
/// `outboundFetch`, which tests replace.
export function mcpOAuthRoutes(ctx: AppContext, outboundFetch: OutboundFetch = createOutboundFetch(ctx.env.oauthPrivateNetworks)) {
  const app = new Hono<{ Variables: ApiVariables }>();

  /// Advisory auth discovery for the add-server flow. No result does not
  /// classify the server as public; it only means no protected-resource
  /// metadata was found and the user must choose.
  app.post("/universes/:id/mcp-servers/discover-auth", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    if (!access.actions.has("configureResource")) return c.json({ error: "universe permission required: configureResource" }, 403);
    const body = await parseBody(c, discoverSchema);
    if (!body.ok) return body.response;
    try {
      const metadata = await withTimeout(
        discoverOAuthProtectedResourceMetadata(body.data.serverUrl, {}, outboundFetch),
        DISCOVERY_TIMEOUT_MS,
      );
      return c.json({ oauth: {
        resource: metadata.resource,
        authorizationServers: metadata.authorization_servers ?? [],
        scopesSupported: metadata.scopes_supported ?? [],
      } });
    } catch {
      return c.json({ oauth: null });
    }
  });

  app.post("/universes/:id/mcp-servers/:serverId/oauth/start", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, startSchema);
    if (!body.ok) return body.response;
    return withSignInErrors(c, async () => {
      const auth = getAuth(c);
      if (auth.principal.kind !== "user") throw new GateRefusal(403, "a person signs in to an MCP server");
      if (!access.actions.has("configureResource")) throw new GateRefusal(403, "universe permission required: configureResource");
      const client = universeClient(ctx, access.universe, access.caller);
      const { server } = await client.call("mcp/servers/read", { serverId: c.req.param("serverId") });
      const policy = oauthPolicy(server);
      if (!policy) throw new SignInFailure(409, "MCP server does not use OAuth");
      const resource = body.data.audience ?? policy.resource;
      const scopes = body.data.scopes ?? policy.scopes_default ?? [];
      const redirectUri = platformUrl(ctx.env, MCP_OAUTH_CALLBACK_PATH);

      const { authorizationServerUrl, metadata } = await discoverAuthorizationServer(server.serverUrl, policy, outboundFetch);
      const clientInformation = await clientIdentity(ctx, authorizationServerUrl, metadata, redirectUri, outboundFetch);
      const state = randomBytes(32).toString("base64url");
      const { authorizationUrl, codeVerifier } = await startAuthorization(authorizationServerUrl, {
        metadata, clientInformation, redirectUrl: redirectUri, state, resource,
        ...(scopes.length ? { scope: scopes.join(" ") } : {}),
      }).catch((error: unknown) => { throw new SignInFailure(502, `the authorization server cannot be used: ${describe(error)}`); });

      const table = schema.mcpOAuthSignIns;
      await ctx.db.delete(table).where(lt(table.expiresAt, new Date()));
      const expiresAt = new Date(Date.now() + SIGN_IN_TTL_MS);
      const [row] = await ctx.db.insert(table).values({
        universeId: access.universe.id,
        userId: auth.principal.id,
        serverId: server.serverId,
        serverRevision: server.revision,
        stateHash: stateHash(state),
        codeVerifier,
        redirectUri,
        resource,
        scopes,
        authorization: {
          issuer: metadata.issuer,
          authorizationEndpoint: metadata.authorization_endpoint,
          tokenEndpoint: metadata.token_endpoint,
          scopesSupported: metadata.scopes_supported ?? [],
          clientId: clientInformation.client_id,
          ...(clientInformation.client_secret ? { clientSecret: clientInformation.client_secret } : {}),
          tokenEndpointAuthMethod: authMethod(clientInformation.token_endpoint_auth_method),
          issParameterSupported: metadata.authorization_response_iss_parameter_supported === true,
        },
        expiresAt,
      }).returning({ id: table.id });
      return c.json({
        signInId: row!.id,
        authorizeUrl: authorizationUrl.href,
        expiresAtMs: expiresAt.getTime(),
        serverRevision: server.revision,
      }, 201);
    });
  });

  app.get("/universes/:id/mcp-servers/:serverId/oauth/sign-ins/:signInId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    const auth = getAuth(c);
    const signInId = c.req.param("signInId");
    if (!access || auth.principal.kind !== "user" || !z.uuid().safeParse(signInId).success) return c.json({ error: "not found" }, 404);
    const table = schema.mcpOAuthSignIns;
    const [row] = await ctx.db.select().from(table).where(and(
      eq(table.id, signInId),
      eq(table.universeId, access.universe.id),
      eq(table.userId, auth.principal.id),
      eq(table.serverId, c.req.param("serverId")),
    ));
    if (!row) return c.json({ error: "not found" }, 404);
    const expired = row.status === "pending" && row.expiresAt.getTime() <= Date.now();
    return c.json({
      signInId: row.id,
      status: expired ? "expired" : row.status,
      ...(row.credentialId ? { credentialId: row.credentialId } : {}),
      ...(row.error ? { error: row.error } : {}),
      expiresAtMs: row.expiresAt.getTime(),
      createdAtMs: row.createdAt.getTime(),
      updatedAtMs: row.updatedAt.getTime(),
    });
  });

  return app;
}

/// The authorization server's redirect, served under `/api/oauth` beside the
/// client metadata document. It needs the browser session of the user who
/// started the sign-in, which the redirect carries.
export function mcpOAuthCallbackRoutes(ctx: AppContext, outboundFetch: OutboundFetch = createOutboundFetch(ctx.env.oauthPrivateNetworks)) {
  const app = new Hono<{ Variables: ApiVariables }>();

  /// The authorization server's redirect. Only the user who started the
  /// sign-in completes it; the code is redeemed once, then the credential is
  /// written and bound to the server revision the sign-in started from.
  app.get("/callback", async (c) => {
    const query = c.req.query();
    if (!query.state) return resultPage(c, 400, "This sign-in link is incomplete. Start the sign-in again in Lightspeed.");
    const table = schema.mcpOAuthSignIns;
    const [row] = await ctx.db.select().from(table).where(eq(table.stateHash, stateHash(query.state)));
    if (!row) return resultPage(c, 404, "This sign-in is unknown or has expired. Start it again in Lightspeed.");
    const auth = getAuth(c);
    if (auth.principal.kind !== "user" || auth.principal.id !== row.userId) {
      return resultPage(c, 403, "This sign-in was started by another user.");
    }
    if (row.status === "completed") return resultPage(c, 200, SIGNED_IN);
    if (row.status === "failed") return resultPage(c, 400, failureText(row.error));
    // Claiming the verifier makes the code redeemable once, even when the
    // browser repeats the redirect.
    const [claimed] = await ctx.db.update(table).set({ codeVerifier: null })
      .where(and(eq(table.id, row.id), eq(table.status, "pending"), isNotNull(table.codeVerifier)))
      .returning({ id: table.id });
    if (!claimed || !row.codeVerifier) return resultPage(c, 409, "This sign-in is already being completed in another tab.");

    let outcome: { credentialId: string } | { error: string };
    try {
      if (row.expiresAt.getTime() <= Date.now()) throw new SignInFailure(400, "the sign-in expired; connect again");
      if (query.error) {
        if (CLIENT_REJECTED.has(query.error)) forgetClient(ctx, row);
        const detail = query.error_description ? `: ${query.error_description}` : "";
        throw new SignInFailure(400, `the authorization server refused (${query.error}${detail})`);
      }
      if (!query.code) throw new SignInFailure(400, "the authorization server returned no code");
      outcome = { credentialId: await completeSignIn(ctx, c, row, row.codeVerifier, query.code, query.iss, outboundFetch) };
    } catch (error) {
      outcome = { error: failureReason(error) };
    }
    const { clientSecret: _secret, ...authorization } = row.authorization;
    await ctx.db.update(table).set({
      status: "credentialId" in outcome ? "completed" : "failed",
      credentialId: "credentialId" in outcome ? outcome.credentialId : null,
      error: "error" in outcome ? truncate(outcome.error) : null,
      codeVerifier: null,
      authorization,
    }).where(eq(table.id, row.id));
    return "credentialId" in outcome ? resultPage(c, 200, SIGNED_IN) : resultPage(c, 400, failureText(outcome.error));
  });

  return app;
}

const SIGNED_IN = "Signed in. You can close this tab and return to Lightspeed.";

/// Redeems the code, writes the token set to the universe's own vault and
/// binds it to the server. Returns the new credential's id.
async function completeSignIn(
  ctx: AppContext,
  c: ApiContext,
  row: SignInRow,
  codeVerifier: string,
  code: string,
  iss: string | undefined,
  outboundFetch: OutboundFetch,
): Promise<string> {
  const auth = getAuth(c);
  const access = await universeForPrincipal(ctx, auth, { platformId: row.universeId });
  if (!access?.actions.has("configureResource")) throw new SignInFailure(403, "you may no longer configure this universe's MCP servers");
  const client = universeClient(ctx, access.universe, access.caller);
  const { server } = await client.call("mcp/servers/read", { serverId: row.serverId });
  if (server.revision !== row.serverRevision || !oauthPolicy(server)) {
    throw new SignInFailure(409, "the server changed during sign-in; connect again");
  }

  const settings = row.authorization;
  // Carrying the RFC 9207 flag makes the exchange refuse a callback without
  // `iss` from a server that promised to send one.
  const metadata = {
    issuer: settings.issuer,
    authorization_endpoint: settings.authorizationEndpoint,
    token_endpoint: settings.tokenEndpoint,
    response_types_supported: ["code"],
    token_endpoint_auth_methods_supported: [wireAuthMethod(settings.tokenEndpointAuthMethod)],
    authorization_response_iss_parameter_supported: settings.issParameterSupported === true,
  } satisfies AuthorizationServerMetadata;
  const tokens = await exchangeAuthorization(settings.issuer, {
    metadata,
    clientInformation: {
      client_id: settings.clientId,
      ...(settings.clientSecret ? { client_secret: settings.clientSecret } : {}),
      token_endpoint_auth_method: wireAuthMethod(settings.tokenEndpointAuthMethod),
      redirect_uris: [row.redirectUri],
    },
    authorizationCode: code,
    ...(iss ? { iss } : {}),
    codeVerifier,
    redirectUri: row.redirectUri,
    resource: row.resource,
    fetchFn: outboundFetch,
  }).catch((error: unknown) => {
    if (error instanceof OAuthError && CLIENT_REJECTED.has(error.code)) forgetClient(ctx, row);
    throw new SignInFailure(502, `the authorization server did not issue tokens: ${describe(error)}`);
  });

  const vault = access.universe.lightspeedUniverseId;
  const { credential } = await client.call("credentials/create", credentialParams(vault, server, row, tokens, Date.now()));
  try {
    await client.call("mcp/servers/put", {
      server: mcpServerInputWithOAuthCredential(server, credential.credentialId),
      expectedRevision: server.revision,
    });
  } catch (error) {
    await client.call("credentials/revoke", { vault, credentialId: credential.credentialId }).catch(() => undefined);
    throw error;
  }
  await revokeReplacedCredential(client, vault, server, credential.credentialId);
  // The connection is in place once bound; a failed audit write is logged
  // rather than reported as a failed sign-in the user would retry.
  await auditAsSubject(ctx.db, auth, {
    action: "mcp.oauth.connect",
    targetId: server.serverId,
    universeId: access.universe.id,
    // `credentialId` names the caller's Platform credential in every audit event.
    details: { serverId: server.serverId, mcpCredentialId: credential.credentialId },
  }).catch((error: unknown) => console.error("MCP sign-in could not write its audit event", error));
  return credential.credentialId;
}

/// The token set as a brokered credential in the universe's own vault, with
/// what the runtime needs to refresh it.
export function credentialParams(vault: string, server: McpServerView, row: Pick<SignInRow, "resource" | "scopes" | "authorization">, tokens: OAuthTokens, nowMs: number): CredentialCreateParams {
  const settings = row.authorization;
  const granted = tokens.scope?.split(" ").filter(Boolean) ?? [];
  return {
    vault,
    providerId: `mcp:${server.serverId}`,
    displayName: server.displayName ?? server.serverId,
    exposure: "brokered",
    secret: tokens.access_token,
    scopes: granted.length ? granted : row.scopes,
    audience: row.resource,
    ...(tokens.expires_in !== undefined ? { expiresAtMs: nowMs + tokens.expires_in * 1000 } : {}),
    oauth: {
      kind: "mcp",
      ...(tokens.refresh_token ? { refreshToken: tokens.refresh_token } : {}),
      tokenEndpoint: settings.tokenEndpoint,
      authorizationEndpoint: settings.authorizationEndpoint,
      clientId: settings.clientId,
      ...(settings.clientSecret ? { clientSecret: settings.clientSecret } : {}),
      tokenEndpointAuthMethod: settings.tokenEndpointAuthMethod,
      issuer: settings.issuer,
      scopesSupported: settings.scopesSupported,
    },
  };
}

/// The full current server document with `credentialId` bound. Every field
/// is copied, request headers included, because a put replaces the server.
export function mcpServerInputWithOAuthCredential(server: McpServerView, credentialId: string): McpServerInput {
  const { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, credential: _credential, status, ...input } = server;
  return {
    ...input,
    credential: { type: "credential", credentialId },
    status: status === "needsAuthConfig" ? "active" : status,
  };
}

/// Revokes the sign-in credential the server used before, once the new one
/// is bound. Only this server's own-vault sign-in credential is revoked, and
/// only while no other server is bound to it: a shared, hand-made or other
/// server's credential, or one another server also uses, stays.
async function revokeReplacedCredential(client: UniverseClient, vault: string, server: McpServerView, replacedBy: string): Promise<void> {
  const previous = server.credential;
  if (!previous || previous.credentialId === replacedBy) return;
  const ownVault = (binding: { vault?: string | null }) => !binding.vault || binding.vault.toLowerCase() === vault.toLowerCase();
  if (!ownVault(previous)) return;
  try {
    const { credential } = await client.call("credentials/read", { vault, credentialId: previous.credentialId });
    if (credential.providerKind !== "mcpOAuth" || credential.providerId !== `mcp:${server.serverId}` || credential.status === "revoked") return;
    const { servers = [] } = await client.call("mcp/servers/list", {});
    const stillUsed = servers.some((other) => other.serverId !== server.serverId
      && other.credential?.credentialId === previous.credentialId && ownVault(other.credential));
    if (!stillUsed) await client.call("credentials/revoke", { vault, credentialId: previous.credentialId });
  } catch (error) {
    console.warn("MCP sign-in could not revoke the replaced credential", describe(error));
  }
}

function oauthPolicy(server: McpServerView): OAuthPolicy | null {
  const policy = server.authPolicy;
  return policy.type === "optionalOAuth" || policy.type === "requiredOAuth" ? policy : null;
}

/// The authorization server and its metadata: the policy's server when it
/// names one, otherwise the one the protected-resource metadata (at the
/// policy's URL, if set) advertises.
async function discoverAuthorizationServer(serverUrl: string, policy: OAuthPolicy, fetchFn: OutboundFetch): Promise<{ authorizationServerUrl: string; metadata: AuthorizationServerMetadata }> {
  try {
    if (policy.authorization_server) {
      const metadata = await discoverAuthorizationServerMetadata(policy.authorization_server, { fetchFn });
      if (metadata) return { authorizationServerUrl: policy.authorization_server, metadata };
    } else {
      const info = await discoverOAuthServerInfo(serverUrl, {
        fetchFn,
        ...(policy.protected_resource_metadata_url ? { resourceMetadataUrl: new URL(policy.protected_resource_metadata_url) } : {}),
      });
      if (info.authorizationServerMetadata) return { authorizationServerUrl: info.authorizationServerUrl, metadata: info.authorizationServerMetadata };
    }
  } catch (error) {
    throw new SignInFailure(502, `authorization server discovery failed: ${describe(error)}`);
  }
  throw new SignInFailure(502, "the MCP server's authorization server publishes no metadata");
}

/// Clients the Platform registered, per authorization server and redirect
/// URI, kept while the process runs: registering on every sign-in exhausts
/// servers that limit dynamic registration. A restart registers once more.
const registeredClients = new WeakMap<AppContext, Map<string, OAuthClientInformationFull>>();

function registrationKey(issuer: string, redirectUri: string): string {
  return `${issuer} ${redirectUri}`;
}

/// The Platform's client id at this authorization server: its client-id
/// metadata document URL where the server accepts one and the Platform is
/// served over https, otherwise a dynamically registered client, reused by
/// later sign-ins there.
async function clientIdentity(ctx: AppContext, authorizationServerUrl: string, metadata: AuthorizationServerMetadata, redirectUri: string, fetchFn: OutboundFetch): Promise<OAuthClientInformationFull> {
  const clientMetadata = mcpOAuthClientMetadata(ctx.env);
  const supported = metadata.token_endpoint_auth_methods_supported ?? [];
  const documentAccepted = metadata.client_id_metadata_document_supported === true;
  if (documentAccepted && new URL(clientMetadata.client_id).protocol === "https:") {
    return { ...clientMetadata, token_endpoint_auth_method: "none" };
  }
  let clients = registeredClients.get(ctx);
  if (!clients) registeredClients.set(ctx, clients = new Map());
  const key = registrationKey(metadata.issuer, redirectUri);
  const known = clients.get(key);
  if (known) return known;
  if (!metadata.registration_endpoint) {
    throw new SignInFailure(502, "the authorization server supports neither client ID metadata documents nor dynamic client registration");
  }
  const { client_id: _documentUrl, ...registration } = clientMetadata;
  const registered = await registerClient(authorizationServerUrl, { metadata, clientMetadata: registration, fetchFn })
    .catch((error: unknown) => {
      // A server that limits registrations still takes the metadata
      // document, which needs the Platform on a public https URL.
      const hint = documentAccepted ? "; this server also accepts a client ID metadata document, which the Platform uses when it is served over https" : "";
      throw new SignInFailure(502, `client registration failed: ${describe(error)}${hint}`);
    });
  // The stored settings must agree with the method: a public client carries
  // no secret (some servers return one anyway), a confidential one needs it.
  const method = selectClientAuthMethod(registered, supported);
  let client: OAuthClientInformationFull;
  if (method === "none") {
    const { client_secret: _unused, ...publicClient } = registered;
    client = { ...publicClient, token_endpoint_auth_method: method };
  } else if ((method === "client_secret_basic" || method === "client_secret_post") && !registered.client_secret) {
    throw new SignInFailure(502, `the authorization server registered a ${method} client without a client secret`);
  } else {
    client = { ...registered, token_endpoint_auth_method: method };
  }
  clients.set(key, client);
  return client;
}

/// Error codes with which an authorization server refuses the client itself.
const CLIENT_REJECTED: ReadonlySet<string> = new Set(["invalid_client", "unauthorized_client"]);

/// Drops a registration the authorization server no longer accepts, so the
/// next sign-in registers again.
function forgetClient(ctx: AppContext, row: SignInRow): void {
  const clients = registeredClients.get(ctx);
  const key = registrationKey(row.authorization.issuer, row.redirectUri);
  if (clients?.get(key)?.client_id === row.authorization.clientId) clients.delete(key);
}

function authMethod(wire: string | undefined): McpOAuthSignInAuthorization["tokenEndpointAuthMethod"] {
  switch (wire) {
    case "client_secret_basic": return "clientSecretBasic";
    case "client_secret_post": return "clientSecretPost";
    case "none": return "none";
    default: throw new SignInFailure(502, `unsupported token endpoint authentication: ${wire}`);
  }
}

function wireAuthMethod(method: McpOAuthSignInAuthorization["tokenEndpointAuthMethod"]): string {
  return method === "clientSecretBasic" ? "client_secret_basic" : method === "clientSecretPost" ? "client_secret_post" : "none";
}

/// Only a hash is stored, so a database read cannot complete a sign-in.
function stateHash(state: string): string {
  return createHash("sha256").update(state).digest("hex");
}

async function withSignInErrors(c: ApiContext, run: () => Promise<Response>): Promise<Response> {
  return withApiErrors(c, async () => {
    try {
      return await run();
    } catch (error) {
      if (error instanceof SignInFailure) return c.json({ error: error.message }, error.status);
      throw error;
    }
  });
}

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  const timeout = new Promise<never>((_, reject) => { timer = setTimeout(() => reject(new Error("timed out")), ms); });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

/// What the user is told about a failed callback. Unexpected errors (a
/// database error carries its SQL) are logged and not repeated.
function failureReason(error: unknown): string {
  if (error instanceof SignInFailure) return error.message;
  if (error instanceof LightspeedApiError || error instanceof GateRefusal) return `the sign-in could not be completed: ${truncate(error.message)}`;
  console.error("MCP sign-in failed", error);
  return "the sign-in could not be completed";
}

/// A short reason for a failed outbound step; a refused destination names itself.
function describe(error: unknown): string {
  const cause = (error as { cause?: unknown } | null)?.cause;
  if (error instanceof OutboundRefused || cause instanceof OutboundRefused) return (cause instanceof OutboundRefused ? cause : error as OutboundRefused).message;
  return truncate(error instanceof Error ? error.message : String(error));
}

function truncate(text: string): string {
  return text.length > ERROR_LIMIT ? `${text.slice(0, ERROR_LIMIT - 1)}…` : text;
}

function failureText(error: string | null): string {
  return `Sign-in failed: ${error ?? "unknown error"}. Return to Lightspeed and connect again.`;
}

function resultPage(c: ApiContext, status: 200 | 400 | 403 | 404 | 409, message: string): Response {
  c.header("Cache-Control", "no-store");
  return c.html(`<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Lightspeed</title></head><body><p>${escapeHtml(message)}</p></body></html>`, status);
}

function escapeHtml(text: string): string {
  return text.replace(/[&<>"']/g, (char) => `&#${char.charCodeAt(0)};`);
}
