/// Universe MCP server catalog with the engine's put-with-expected-revision
/// semantics, advisory auth discovery, and an OAuth sign-in that approves
/// itself and binds the credential, as the Platform's callback does, so the
/// sign-in dialog's polling path runs end to end.
import { Hono } from "hono";
import type { McpOAuthFlow, McpServer, SecretCredential } from "@/api";
import type { DemoStore, UniverseState } from "../store";
import { managedBy, managedRefusal } from "../template-lock";
import { badRequest, conflict, notFound, parseRequestHeaders, readBody, universeFor } from "./common";

const APPROVALS = new Set<string>(["always", "never"]);
const STATUSES = new Set<string>(["active", "needsAuthConfig", "unverified", "disabled"]);
const OAUTH_POLICIES = new Set<string>(["optionalOAuth", "requiredOAuth"]);
const REQUIRED_POLICIES = new Set<string>(["requiredBearer", "requiredOAuth"]);
const FLOW_TTL_MS = 10 * 60_000;
const APPROVAL_DELAY_MS = 2_500;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stringOrNull(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

function stringList(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === "string") : [];
}

/// Builds the stored record from a client document, applying the engine's
/// defaults and refusing the combinations it refuses.
export function materialize(
  universe: UniverseState,
  input: Record<string, unknown>,
  existing: McpServer | undefined,
): { server: McpServer } | { error: string; status: 400 | 404 } {
  const serverId = typeof input.serverId === "string" ? input.serverId.trim() : "";
  const serverUrl = typeof input.serverUrl === "string" ? input.serverUrl.trim() : "";
  const defaultServerLabel = typeof input.defaultServerLabel === "string"
    ? input.defaultServerLabel.trim()
    : "";
  if (!serverId || !serverUrl || !defaultServerLabel) {
    return { error: "serverId, serverUrl, and defaultServerLabel are required", status: 400 };
  }
  const policyInput = isRecord(input.authPolicy) ? input.authPolicy : null;
  const policyType = policyInput && typeof policyInput.type === "string" ? policyInput.type : "none";
  const authPolicy: McpServer["authPolicy"] = { ...(policyInput ?? {}), type: policyType };
  const credential = isRecord(input.credential) && typeof input.credential.credentialId === "string"
    ? { type: "credential" as const, credentialId: input.credential.credentialId }
    : null;
  const status = typeof input.status === "string" && STATUSES.has(input.status)
    ? (input.status as McpServer["status"])
    : "active";
  if (policyType === "none" && credential) {
    return { error: "MCP servers with auth policy none cannot bind a credential", status: 400 };
  }
  if (REQUIRED_POLICIES.has(policyType) && status === "active" && !credential) {
    return { error: "an active MCP server with a required auth policy needs a credential", status: 400 };
  }
  if (credential && !universe.secrets.credentials.some((candidate) => candidate.credentialId === credential.credentialId)) {
    return { error: `credential not found: ${credential.credentialId}`, status: 404 };
  }
  const parsedHeaders = parseRequestHeaders(input.headers, "MCP server");
  if ("error" in parsedHeaders) {
    return { error: parsedHeaders.error, status: 400 };
  }
  const headers = parsedHeaders.headers;
  for (const header of Object.values(headers)) {
    if (header.type === "credential" && !universe.secrets.credentials.some((credential) => credential.credentialId === header.credentialId)) {
      return { error: `credential not found: ${header.credentialId}`, status: 404 };
    }
  }
  if (input.execution === "provider" && Object.keys(headers).length > 0) {
    return { error: "custom headers require runtime MCP execution", status: 400 };
  }
  const now = Date.now();
  const allowedTools = stringList(input.allowedTools);
  return {
    server: {
      serverId,
      displayName: stringOrNull(input.displayName),
      serverUrl,
      defaultServerLabel,
      description: stringOrNull(input.description),
      allowedTools: allowedTools.length > 0 ? allowedTools : null,
      execution: input.execution === "provider" ? "provider" : "runtime",
      exposure: input.execution !== "provider" && input.exposure === "search" ? "search" : "inject",
      approval: typeof input.approval === "string" && APPROVALS.has(input.approval)
        ? (input.approval as McpServer["approval"])
        : "never",
      deferLoading: typeof input.deferLoading === "boolean"
        ? input.deferLoading
        : null,
      allowPrivateNetwork: input.allowPrivateNetwork === true,
      authPolicy,
      credential,
      ...(Object.keys(headers).length > 0 ? { headers } : {}),
      status,
      revision: existing ? existing.revision + 1 : 1,
      createdAtMs: existing?.createdAtMs ?? now,
      updatedAtMs: now,
    },
  };
}

/// Whether two servers are the same in everything but their credential,
/// status and bookkeeping.
function sameServer(left: McpServer, right: McpServer): boolean {
  const settings = (server: McpServer) => {
    const copy: Record<string, unknown> = { ...server };
    for (const key of ["credential", "status", "revision", "createdAtMs", "updatedAtMs"]) delete copy[key];
    return canonical(copy);
  };
  return settings(left) === settings(right);
}

/// JSON with object keys sorted, so equal records compare equal.
function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (isRecord(value)) {
    return `{${Object.keys(value).sort().filter((key) => value[key] !== undefined).map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`).join(",")}}`;
  }
  return JSON.stringify(value) ?? "null";
}

/// The credential a completed flow leaves behind: brokered, refreshable, owned by
/// the signed-in user like a real MCP OAuth credential.
function mintOAuthCredential(
  store: DemoStore,
  universe: UniverseState,
  server: McpServer,
  scopes: string[],
  audience: string,
): SecretCredential {
  const now = Date.now();
  const credential: SecretCredential = {
    credentialId: store.nextId("cred"),
    providerId: `mcp:${server.serverId}`,
    providerKind: "mcpOAuth",
    displayName: `${server.displayName ?? server.serverId} · ${store.currentUser.name}`,
    subjectHint: store.currentUser.email,
    status: "active",
    exposure: "brokered",
    createdBy: { kind: "actor", id: store.currentUser.id },
    scopes,
    audience,
    hasSecret: true,
    hasRefreshToken: true,
    expiresAtMs: now + 3_600_000,
    lastLeasedAtMs: null,
    leaseCount: 0,
    metadata: {},
    createdAtMs: now,
    updatedAtMs: now,
  };
  universe.secrets.credentials.push(credential);
  return credential;
}

/// Finishes a pending sign-in the way the Platform's callback does: refuses a
/// server edited since the sign-in started, binds a new credential, and revokes
/// the own-vault OAuth credential it replaces.
function approveSignIn(
  store: DemoStore,
  universe: UniverseState,
  flow: McpOAuthFlow,
  serverId: string,
  serverRevision: number,
  scopes: string[],
  audience: string,
): void {
  if (flow.status !== "pending") return;
  const now = Date.now();
  flow.updatedAtMs = now;
  if (flow.expiresAtMs <= now) {
    flow.status = "expired";
    return;
  }
  const server = universe.mcpServers.get(serverId);
  if (!server || server.revision !== serverRevision || !OAUTH_POLICIES.has(server.authPolicy.type)) {
    flow.status = "failed";
    flow.error = "the server changed during sign-in; connect again";
    return;
  }
  const credential = mintOAuthCredential(store, universe, server, scopes, audience);
  const previous = universe.secrets.credentials.find((candidate) =>
    candidate.credentialId === server.credential?.credentialId && candidate.providerKind === "mcpOAuth");
  universe.mcpServers.set(serverId, {
    ...server,
    credential: { type: "credential", credentialId: credential.credentialId },
    status: server.status === "needsAuthConfig" ? "active" : server.status,
    revision: server.revision + 1,
    updatedAtMs: now,
  });
  if (previous && previous.status !== "revoked") {
    previous.status = "revoked";
    previous.updatedAtMs = now;
  }
  flow.status = "completed";
  flow.credentialId = credential.credentialId;
}

export function mcpRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.get("/:id/mcp-servers", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    return c.json([...universe.mcpServers.values()]);
  });

  app.post("/:id/mcp-servers/:serverId/tools/discover", (c) => {
    const universe = universeFor(store, c);
    const server = universe?.mcpServers.get(c.req.param("serverId"));
    if (!universe || !server) return notFound(c);
    if (server.status === "needsAuthConfig" ||
        (REQUIRED_POLICIES.has(server.authPolicy.type) && !server.credential)) {
      return c.json({
        status: "failure" as const,
        code: "credentialAbsent" as const,
        message: "This MCP server needs a credential before its tools can be discovered",
      });
    }
    const valueless = [server.credential?.credentialId, ...Object.values(server.headers ?? {}).map((header) =>
      header.type === "credential" ? header.credentialId : undefined)]
      .map((credentialId) => universe.secrets.credentials.find((credential) => credential.credentialId === credentialId))
      .find((credential) => credential?.providerKind === "staticToken" && credential.status === "active" && !credential.hasSecret);
    if (valueless) {
      return c.json({
        status: "failure" as const,
        code: "credentialAbsent" as const,
        message: `credential ${valueless.credentialId} has no value yet; set it under Credentials or with lightspeed credential replace`,
      });
    }
    return c.json({
      status: "success" as const,
      tools: [
        {
          name: "search",
          title: "Search",
          description: `Search ${server.displayName ?? server.serverId}`,
          annotations: { readOnlyHint: true, openWorldHint: true },
        },
        {
          name: "read",
          title: "Read item",
          description: "Read one item by identifier",
          annotations: { readOnlyHint: true, idempotentHint: true },
        },
        {
          name: "update",
          title: "Update item",
          description: "Update an existing item",
          annotations: { destructiveHint: true },
        },
      ],
    });
  });

  /// Advisory only: https servers that look like protected MCP endpoints
  /// count as OAuth-protected, everything else stays for the user to decide.
  app.post("/:id/mcp-servers/discover-auth", async (c) => {
    if (!universeFor(store, c)) return notFound(c);
    const body = await readBody<{ serverUrl?: unknown }>(c);
    let url: URL;
    try {
      url = new URL(typeof body.serverUrl === "string" ? body.serverUrl : "");
    } catch {
      return badRequest(c, "serverUrl must be a valid URL");
    }
    const protectedLooking = url.protocol === "https:" && /oauth|mcp/i.test(url.href);
    return c.json(
      protectedLooking
        ? {
            oauth: {
              resource: url.href,
              authorizationServers: [url.origin],
              scopesSupported: ["mcp:tools"],
            },
          }
        : { oauth: null },
    );
  });

  app.post("/:id/mcp-servers", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<Record<string, unknown>>(c);
    const serverId = typeof body.serverId === "string" ? body.serverId.trim() : "";
    if (serverId && universe.mcpServers.has(serverId)) {
      return conflict(c, `MCP server ${serverId} already exists`);
    }
    const result = materialize(universe, body, undefined);
    if ("error" in result) return c.json({ error: result.error }, result.status);
    universe.mcpServers.set(result.server.serverId, result.server);
    return c.json(result.server, 201);
  });

  /// Create-or-replace; a `revision` from GET is the CAS guard.
  app.put("/:id/mcp-servers/:serverId", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const serverId = c.req.param("serverId");
    const body = await readBody<Record<string, unknown>>(c);
    if (body.serverId !== serverId) return badRequest(c, "serverId in document does not match URL");
    const existing = universe.mcpServers.get(serverId);
    if (existing && typeof body.revision === "number" && body.revision !== existing.revision) {
      return conflict(c, `expected revision ${body.revision}, got ${existing.revision}`);
    }
    const result = materialize(universe, body, existing);
    if ("error" in result) return c.json({ error: result.error }, result.status);
    // A managed server takes only a new credential or status, as a sign-in
    // writes; it is not disabled unless it already is.
    const owner = managedBy(store, universe, "mcpServer", serverId);
    if (owner && !(existing && sameServer(existing, result.server) && (result.server.status !== "disabled" || existing.status === "disabled"))) {
      return managedRefusal(c, owner, "mcpServer", serverId);
    }
    universe.mcpServers.set(serverId, result.server);
    return c.json(result.server);
  });

  app.delete("/:id/mcp-servers/:serverId", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const owner = managedBy(store, universe, "mcpServer", c.req.param("serverId"));
    if (owner) return managedRefusal(c, owner, "mcpServer", c.req.param("serverId"));
    if (!universe.mcpServers.delete(c.req.param("serverId"))) return notFound(c);
    return c.json({ ok: true });
  });

  /// Nobody signs in anywhere: the "provider" approves after a beat and the
  /// sign-in binds itself, which is enough for the dialog to poll it to completion.
  app.post("/:id/mcp-servers/:serverId/oauth/start", async (c) => {
    const universe = universeFor(store, c);
    const server = universe?.mcpServers.get(c.req.param("serverId"));
    if (!universe || !server) return notFound(c);
    if (!OAUTH_POLICIES.has(server.authPolicy.type)) return conflict(c, "MCP server does not use OAuth");
    const body = await readBody<{ scopes?: unknown; audience?: unknown }>(c);
    const now = Date.now();
    const flow: McpOAuthFlow = {
      signInId: store.nextId("authflow"),
      status: "pending",
      credentialId: null,
      error: null,
      expiresAtMs: now + FLOW_TTL_MS,
      createdAtMs: now,
      updatedAtMs: now,
    };
    universe.oauthFlows.set(flow.signInId, flow);
    const scopes = Array.isArray(body.scopes)
      ? stringList(body.scopes)
      : stringList(server.authPolicy.scopes_default);
    const audience = typeof body.audience === "string"
      ? body.audience
      : typeof server.authPolicy.resource === "string"
        ? server.authPolicy.resource
        : server.serverUrl;
    setTimeout(
      () => approveSignIn(store, universe, flow, server.serverId, server.revision, scopes, audience),
      APPROVAL_DELAY_MS,
    );
    return c.json(
      {
        signInId: flow.signInId,
        authorizeUrl: "#demo-oauth",
        expiresAtMs: flow.expiresAtMs,
        serverRevision: server.revision,
      },
      201,
    );
  });

  app.get("/:id/mcp-servers/:serverId/oauth/sign-ins/:signInId", (c) => {
    const universe = universeFor(store, c);
    const flow = universe?.oauthFlows.get(c.req.param("signInId"));
    if (!universe || !flow) return notFound(c);
    if (flow.status === "pending" && flow.expiresAtMs <= Date.now()) {
      flow.status = "expired";
      flow.updatedAtMs = Date.now();
    }
    return c.json(flow);
  });

  return app;
}
