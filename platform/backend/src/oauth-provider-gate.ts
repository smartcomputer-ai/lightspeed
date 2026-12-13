// The OAuth provider endpoints the Platform serves, and what each accepts.
// Everything else the provider (or the JWT plugin) registers stays unserved:
// client and consent management, dynamic registration, introspection,
// end-session and the JWT plugin's session token endpoint.
import type { Db } from "@lightspeed-ai/platform-db";
import type { ServerEnv } from "./env.js";
import { tokenRequestAllowed, verifyAppAccessToken } from "./oauth-apps.js";

/** RFC 8414 puts the issuer's path after the well-known segment, outside the auth base path. */
export const OAUTH_AUTHORIZATION_SERVER_METADATA_PATH = "/.well-known/oauth-authorization-server/api/auth";
export const OAUTH_PROVIDER_PATHS = new Set([
  "/oauth2/authorize", "/oauth2/token", "/oauth2/revoke", "/oauth2/userinfo", "/jwks",
  "/.well-known/openid-configuration", OAUTH_AUTHORIZATION_SERVER_METADATA_PATH,
]);

// `resource` would make the provider issue JWT access tokens, which admission
// cannot revoke per request; request objects are not supported.
const REFUSED_PARAMETERS = ["resource", "request", "request_uri"];
const MAX_FORM_BYTES = 8192;

interface Gate {
  db: Db;
  env: ServerEnv;
  handler: (request: Request) => Promise<Response>;
  /** Whether the request's cookie holds a browser session the Platform admits. */
  browserSession: (headers: Headers) => Promise<boolean>;
}

const noStore = { "cache-control": "no-store", pragma: "no-cache" };
function oauthError(error: string, description: string, status = 400, extra: Record<string, string> = {}) {
  return Response.json({ error, error_description: description }, { status, headers: { ...noStore, ...extra } });
}

async function readForm(request: Request): Promise<URLSearchParams | null> {
  if (request.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase() !== "application/x-www-form-urlencoded") return null;
  const reader = request.body?.getReader();
  if (!reader) return new URLSearchParams();
  const chunks: Uint8Array[] = []; let size = 0;
  try {
    for (;;) {
      const next = await reader.read(); if (next.done) break;
      size += next.value.byteLength;
      if (size > MAX_FORM_BYTES) { await reader.cancel(); return null; }
      chunks.push(next.value);
    }
  } finally { reader.releaseLock(); }
  return new URLSearchParams(Buffer.concat(chunks).toString("utf8"));
}

export async function handleOAuthProviderRequest(request: Request, path: string, gate: Gate): Promise<Response> {
  const authorization = request.headers.get("authorization");
  switch (path) {
    case "/oauth2/authorize": {
      if (request.method !== "GET") return oauthError("invalid_request", "Use GET for authorization requests", 405);
      // Only a person's browser authorizes an app: never a bearer session.
      if (authorization !== null) return oauthError("invalid_request", "Authorization requests carry no authorization header");
      const url = new URL(request.url);
      if (REFUSED_PARAMETERS.some(name => url.searchParams.has(name))) return oauthError("invalid_request", "resource, request and request_uri are not supported");
      // The Organization Admin's registration is the consent: there is no
      // consent screen to force.
      const prompt = url.searchParams.get("prompt");
      if (prompt !== null) {
        const kept = prompt.split(" ").filter(value => value && value !== "consent");
        if (kept.length) url.searchParams.set("prompt", kept.join(" ")); else url.searchParams.delete("prompt");
      }
      const headers = new Headers(request.headers);
      // A session the Platform would not admit counts as signed out, so the
      // provider sends the person to sign in again.
      if (headers.has("cookie") && !await gate.browserSession(headers)) headers.delete("cookie");
      return gate.handler(new Request(url, { method: "GET", headers }));
    }
    case "/oauth2/token":
    case "/oauth2/revoke": {
      if (request.method !== "POST") return oauthError("invalid_request", "Use POST", 405);
      // Clients authenticate with HTTP Basic or in the form, never with a session.
      if (authorization !== null && !/^Basic [A-Za-z0-9+/=]+$/.test(authorization)) return oauthError("invalid_client", "Only HTTP Basic client authentication is accepted", 401);
      const form = await readForm(request);
      if (!form) return oauthError("invalid_request", "Send an application/x-www-form-urlencoded body of at most 8 KiB");
      if (REFUSED_PARAMETERS.some(name => form.has(name))) return oauthError("invalid_target", "resource is not supported");
      if (path === "/oauth2/token" && !await tokenRequestAllowed(gate.db, gate.env, form)) return oauthError("invalid_grant", "The person no longer has access to this app; sign in again");
      const headers = new Headers(request.headers);
      headers.delete("content-length");
      headers.delete("cookie");
      return gate.handler(new Request(request.url, { method: "POST", headers, body: form.toString() }));
    }
    case "/oauth2/userinfo": {
      if (request.method !== "GET") return oauthError("invalid_request", "Use GET", 405);
      const match = authorization ? /^Bearer ([^\s,]+)$/i.exec(authorization) : null;
      // The same admission as the API: a disabled app, a person who left the
      // organization or a revoked grant gets no identity either.
      const verified = match ? await verifyAppAccessToken(gate.db, gate.env, match[1]!) : null;
      if (!verified) return oauthError("invalid_token", "The access token is not valid", 401, { "www-authenticate": 'Bearer error="invalid_token"' });
      const headers = new Headers({ authorization: authorization! });
      return gate.handler(new Request(request.url, { method: "GET", headers }));
    }
    default: {
      // Discovery and signing keys are public documents.
      if (request.method !== "GET") return oauthError("invalid_request", "Use GET", 405);
      return gate.handler(new Request(request.url, { method: "GET" }));
    }
  }
}
