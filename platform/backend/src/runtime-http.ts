import { retireEnvironmentPublication } from "./application-retirement.js";
import { listOrganizationsForPrincipal, withOwnerNames } from "./organization-access.js";
import type { DeploymentAction, PlatformConnectionDetails } from "@lightspeed-ai/platform-shared";
import { Agent } from "undici";
import { Hono, type Context } from "hono";
import { LightspeedApiError, type ConnectionResponse, type UniverseWatchParams } from "@lightspeed-ai/sdk";
import { HTTP_CONTRACT_REVISION, HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import type { AppContext, ApiVariables } from "./context.js";
import { administersDeployment, deploymentAllows, enforceRestrictions, getAuth, principalDeploymentActions, principalIdentity } from "./auth-context.js";
import { HTTPException } from "hono/http-exception";
import { clientOptions, deploymentClient, GateRefusal, isOwnVault, TemplateLockRefusal, universeClient } from "./runtime-client.js";
import { ADMIN_OPERATIONS, MEMBER_OPERATIONS, NATIVE_OPERATIONS } from "./runtime-admission.js";
import { VAULT_METHOD_ACTIONS } from "./routes/method-actions.js";
import { deleteManagedUniverse, listUniverseAccesses, renameManagedUniverse, universeForRequest, updateUniverseLifecycle } from "./routes/universes.js";
import { auditAsSubject } from "./identity-audit.js";
import { TEMPLATE_STORE_REFERENCE, templateStoreUniverseId } from "./template-store.js";
import { deleteEnvironmentProvider } from "./environment-provider-attachments.js";
import { deleteSharedVault, resolveSharedVault } from "./vault-attachments.js";
import type { AuthContext } from "./auth-context.js";

type HttpOperation = (typeof HTTP_OPERATIONS)[keyof typeof HTTP_OPERATIONS];
type ApiContext = Context<{ Variables: ApiVariables }>;
// A compose returns headers only after object storage has verified the complete file.
const composeDispatcher = new Agent({ headersTimeout: 0 });
const MIB = 1024 * 1024;
const MAX_POLICY_BODY = MIB;
/// Operations whose inspected body may exceed `MAX_POLICY_BODY`: a template
/// with inlined workspace files (2 MiB of canonical content, more as sent),
/// and the writes the template lock reads that streamed without a Platform
/// limit before it: a credential's secret, a profile's instructions, and a
/// new session's inline profile.
const POLICY_BODY_LIMITS: Readonly<Record<string, number>> = {
  "platform/templates/put": 4 * MIB,
  "platform/universes/document/put": 4 * MIB,
  "credentials/create": 4 * MIB,
  "credentials/put": 4 * MIB,
  "profiles/create": 4 * MIB,
  "profiles/put": 4 * MIB,
  "session/start": 4 * MIB,
};

/// What can be done in the template store through these routes: upload a
/// template's files and commit their snapshots, and read them back. Each is
/// content-addressed, so none overwrites or removes anything another
/// template holds. Workspaces there are the Platform's alone.
const TEMPLATE_STORE_OPERATIONS: ReadonlySet<string> = new Set([
  "blobs/has", "blobs/put", "blobs/upload", "blobs/compose", "blobs/read", "vfs/snapshots/commit", "vfs/snapshots/read",
]);

/// The most bytes `policyBody` reads for an operation.
export function policyBodyLimit(operation: string | undefined): number {
  return (operation !== undefined && Object.hasOwn(POLICY_BODY_LIMITS, operation) ? POLICY_BODY_LIMITS[operation] : undefined) ?? MAX_POLICY_BODY;
}

/** Only explicitly reviewed operations become routes. The runtime contract owns
 * every verb, path and field location; Platform owns admission and identity. */
export function runtimeHttpRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.onError((error, c) => {
    if (error instanceof HTTPException) return problem(c, error.status, error.status === 401 ? "unauthenticated" : error.status === 413 ? "invalidRequest" : "forbidden", error.message);
    // A conflict like any other, so that every client parses it; the extra
    // fields name the template that manages the resource.
    if (error instanceof TemplateLockRefusal) return problem(c, 409, "conflict", error.message, { templateId: error.templateId, templateHandle: error.templateHandle, owner: error.owner });
    if (error instanceof GateRefusal) return problem(c, error.status, error.status === 404 ? "notFound" : error.status === 400 ? "invalidRequest" : error.status === 409 ? "conflict" : "forbidden", error.message);
    if (error instanceof LightspeedApiError) return new Response(JSON.stringify(error.payload), { status: error.status, headers: { "content-type": "application/problem+json" } });
    console.error("runtime API request failed", error);
    return problem(c, 502, "internal", "runtime unavailable");
  });
  for (const spec of Object.values(HTTP_OPERATIONS)) {
    if (![MEMBER_OPERATIONS, ADMIN_OPERATIONS, NATIVE_OPERATIONS].some(set => set.has(spec.operationId))) continue;
    const path = spec.path.replace(/^\/api\/v1/, "").replace(/\{([^}]+)\}/g, ":$1");
    app.on(spec.method, path, async c => {
      if (c.req.method !== spec.method) return problem(c, 405, "invalidRequest", "method not allowed");
      const auth = getAuth(c);
      enforceRestrictions(auth, { operation: spec.operationId });
      const requestedRevision = c.req.header("x-lightspeed-contract-revision");
      if (requestedRevision && requestedRevision !== HTTP_CONTRACT_REVISION) return problem(c, 409, "invalidRequest", "unsupported API contract revision");
      const connection = await deploymentClient(ctx.env).call("initialize", {}, { signal: c.req.raw.signal });
      if (connection.contractRevision !== HTTP_CONTRACT_REVISION || connection.runtime !== "runtime") return problem(c, 502, "invalidRequest", "runtime API contract does not match Platform");
      if (NATIVE_OPERATIONS.has(spec.operationId)) return nativeOperation(ctx, c, spec.operationId, connection);
      const options = clientOptions(ctx.env, { "x-lightspeed-actor": auth.actorId });
      const url = new URL(options.endpoint);
      const incoming = new URL(c.req.url);
      let upstreamPath: string = spec.path;
      let params: Record<string, unknown> = {};
      const reference = c.req.param("universe");
      if (reference === TEMPLATE_STORE_REFERENCE && MEMBER_OPERATIONS.has(spec.operationId)) {
        // The template store: whoever manages templates uploads their files
        // and reads them back for an export, and does nothing else there.
        if (!TEMPLATE_STORE_OPERATIONS.has(spec.operationId)) throw new GateRefusal(404, `${spec.operationId} is not available in the template store`);
        if (!administersDeployment(auth, "manageTemplates")) throw new GateRefusal(403, "deployment permission required: manageTemplates");
        enforceRestrictions(auth, { operation: spec.operationId, write: spec.method !== "GET" });
        upstreamPath = upstreamPath.replace("{universe}", encodeURIComponent(await templateStoreUniverseId(ctx)));
        for (const field of spec.pathFields) upstreamPath = upstreamPath.replace(`{${field.parameter}}`, encodeURIComponent(c.req.param(field.parameter)!));
        url.pathname = url.pathname.replace(/\/$/, "") + upstreamPath.replace(/^\/api\/v1/, "");
        url.search = incoming.search;
        return forward(c.req.raw, url, options.headers, spec);
      }
      if (MEMBER_OPERATIONS.has(spec.operationId)) {
        // A vault method reaches the own vault of a universe the caller can
        // reach, named by the universe's id: a handle could name a shared
        // vault. Any other reference is a shared vault, open only to an
        // unrestricted credential holding manageVaults.
        const vault = spec.operationId in VAULT_METHOD_ACTIONS ? c.req.param("vault") ?? "" : undefined;
        const access = await universeForRequest(ctx, c, vault ?? reference ?? "");
        if (vault !== undefined && (!access || !isOwnVault(vault, access.universe.lightspeedUniverseId))) {
          if (!administersSharedVaults(auth)) throw new GateRefusal(404, "vault not found");
          enforceRestrictions(auth, { operation: spec.operationId, write: spec.method !== "GET" });
          // Forward only the id the runtime resolved as a shared vault: a
          // UUID naming some universe would otherwise reach its own vault.
          const shared = await resolveSharedVault(ctx, vault);
          upstreamPath = upstreamPath.replace("{vault}", encodeURIComponent(shared.vaultId));
          for (const field of spec.pathFields) upstreamPath = upstreamPath.replace(`{${field.parameter}}`, encodeURIComponent(c.req.param(field.parameter)!));
          url.pathname = url.pathname.replace(/\/$/, "") + upstreamPath.replace(/^\/api\/v1/, "");
          url.search = incoming.search;
          // A dry run, such as `config diff` comparing a secret, writes nothing and is not audited as a write.
          const dryRun = spec.method !== "GET" && (await c.req.raw.clone().json().catch(() => null) as { dryRun?: unknown } | null)?.dryRun === true;
          const response = await forward(c.req.raw, url, options.headers, spec);
          if (spec.method !== "GET" && !dryRun && response.ok) await auditAsSubject(ctx.db, auth, { action: "vault.api", targetId: shared.vaultId, details: { operation: spec.operationId } });
          return response;
        }
        if (!access) throw new GateRefusal(404, "universe not found");
        enforceRestrictions(auth, { operation: spec.operationId, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: spec.method !== "GET" });
        upstreamPath = upstreamPath.replace("{universe}", encodeURIComponent(access.universe.lightspeedUniverseId));
        if (vault !== undefined) upstreamPath = upstreamPath.replace("{vault}", encodeURIComponent(access.universe.lightspeedUniverseId));
        const client = universeClient(ctx, access.universe, access.caller);
        let body: string | undefined;
        // A credential can permit steering but exclude cancellation even when
        // the member's role permits both. Only conversion requires both.
        const operations = auth.credential.restrictions.operations;
        const checkQueuedSteering = spec.operationId === "session/runs/steer"
          && operations && !operations.includes("session/runs/cancel");
        if (checkQueuedSteering || client.needsPolicyBody(spec.operationId)) {
          const parsed = await policyBody(c.req.raw, { operation: spec.operationId });
          if (checkQueuedSteering && parsed.queuedRunId != null) {
            enforceRestrictions(auth, { operation: "session/runs/cancel" });
          }
          if (spec.pathFields.some(field => ownsField(parsed, field.field))) return problem(c, 400, "invalidRequest", "path-owned field must not appear in the body");
          // Path fields go into the parsed body, which may nest them (`server.serverId`).
          params = parsed;
          for (const field of spec.pathFields) setField(params, field.field, c.req.param(field.parameter));
          const decision = await client.authorizeOperation(spec.operationId, params, { signal: c.req.raw.signal });
          if (decision.response !== undefined) return c.json(decision.response);
          const authorized = decision.params;
          for (const field of spec.pathFields) deleteField(authorized, field.field);
          body = JSON.stringify(authorized);
        } else {
          for (const field of spec.pathFields) setField(params, field.field, c.req.param(field.parameter));
          const decision = await client.authorizeOperation(spec.operationId, params, { signal: c.req.raw.signal });
          if (decision.response !== undefined) return c.json(decision.response);
          const authorized = decision.params;
          if (spec.operationId === "session/list" && authorized.visibleTo) incoming.searchParams.set("visibleTo", String(authorized.visibleTo));
          if (spec.operationId === "session/delete") {
            incoming.searchParams.set("softDelete", "true");
            if (authorized.sharedOnly) incoming.searchParams.set("sharedOnly", "true");
          }
        }
        if (spec.operationId === "universe/watch") {
          const kinds = incoming.searchParams.getAll("kinds");
          if (kinds.some(kind => !["session", "bot", "environment", "workspace"].includes(kind))) return problem(c, 400, "invalidRequest", "invalid watch kind");
          const watch = client.authorizeWatch({ ...(kinds.length ? { kinds: kinds as UniverseWatchParams["kinds"] } : {}), visibleTo: incoming.searchParams.get("visibleTo") });
          incoming.searchParams.delete("kinds");
          for (const kind of watch.kinds ?? []) incoming.searchParams.append("kinds", kind);
          incoming.searchParams.delete("visibleTo");
          if (watch.visibleTo) incoming.searchParams.set("visibleTo", watch.visibleTo);
        }
        for (const field of spec.pathFields) upstreamPath = upstreamPath.replace(`{${field.parameter}}`, encodeURIComponent(c.req.param(field.parameter)!));
        url.pathname = url.pathname.replace(/\/$/, "") + upstreamPath.replace(/^\/api\/v1/, "");
        url.search = incoming.search;
        const response = await forward(c.req.raw, url, options.headers, spec, body);
        if (spec.operationId === "environments/close" && response.ok) {
          await retireEnvironmentPublication(ctx.db, access, c.req.param("environmentId")!);
        }
        // The runtime records the person as the actor; the Platform records
        // which app they acted through, so a change made in an app names both.
        if (auth.credential.kind === "oauthApp" && spec.method !== "GET" && response.ok) {
          await auditAsSubject(ctx.db, auth, { action: "app.api", universeId: access.universe.lightspeedUniverseId, details: { operation: spec.operationId } });
        }
        return response;
      }
      const required = deploymentActionFor(spec.operationId);
      if (!deploymentAllows(auth, required)) throw new GateRefusal(403, `deployment permission required: ${required}`);
      if (!reference) enforceRestrictions(auth, { operation: spec.operationId, write: spec.method !== "GET" });
      if (!reference && (auth.credential.restrictions.organizationIds || auth.credential.restrictions.universeIds)) throw new GateRefusal(403, "deployment operation is outside credential resource scope");
      // Deployment routes with a universe still resolve a Platform-owned resource.
      if (reference) {
        const access = await universeForRequest(ctx, c, reference);
        if (!access) throw new GateRefusal(404, "universe not found");
        enforceRestrictions(auth, { operation: spec.operationId, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: spec.method !== "GET" });
        upstreamPath = upstreamPath.replace("{universe}", encodeURIComponent(access.universe.lightspeedUniverseId));
      }
      for (const field of spec.pathFields) upstreamPath = upstreamPath.replace(`{${field.parameter}}`, encodeURIComponent(c.req.param(field.parameter)!));
      url.pathname = url.pathname.replace(/\/$/, "") + upstreamPath.replace(/^\/api\/v1/, "");
      url.search = incoming.search;
      // Shared vault writes are audited, as the Platform's own vault routes are.
      const vaultWrite = spec.operationId === "deployment/vaults/create" ? String((await c.req.raw.clone().json().catch(() => null) as { handle?: unknown } | null)?.handle ?? "")
        : spec.operationId === "deployment/vaults/put" ? c.req.param("vault")! : undefined;
      const response = await forward(c.req.raw, url, options.headers, spec);
      if (vaultWrite !== undefined && response.ok) await auditAsSubject(ctx.db, auth, { action: "vault.api", targetId: vaultWrite, details: { operation: spec.operationId } });
      return response;
    });
  }
  app.all("*", c => problem(c, 404, "notFound", "operation not exposed by Platform"));
  return app;
}

/** Shared vaults are deployment state: a principal holding `manageVaults`
 * (a Platform Admin, or a deployment workload given it) reaches them with a
 * credential not narrowed to some organizations or universes. */
function administersSharedVaults(auth: AuthContext): boolean {
  return administersDeployment(auth, "manageVaults");
}

/** The deployment permission a deployment administration operation needs:
 * shared vaults have their own; everything else is deployment configuration. */
function deploymentActionFor(operation: string): DeploymentAction {
  return operation.startsWith("deployment/vaults/") ? "manageVaults" : "configureDeployment";
}

/** An `application/problem+json` response. `extra` adds members a client
 * may read beyond the standard ones; they never replace those. */
export function problem(_c: unknown, status: number, kind: string, detail: string, extra: Record<string, unknown> = {}) {
  return new Response(JSON.stringify({ ...extra, type: "about:blank", title: detail, detail, status, kind }), { status, headers: { "content-type": "application/problem+json" } });
}

/** Body inspection is an explicit policy exception. Reject lossy JS numeric
 * values before rewriting, rather than silently rounding a Rust integer.
 * With `optional`, an empty body reads as `{}`: whether a request has a body
 * cannot be told from `request.body`, which a Node server sets for every
 * method but GET and HEAD, sent or not. `operation` selects the size limit
 * (`policyBodyLimit`). */
export async function policyBody(request: Request, options: { optional?: boolean; operation?: string } = {}): Promise<Record<string, unknown>> {
  const limit = policyBodyLimit(options.operation);
  const tooLarge = () => new HTTPException(413, { message: `policy-inspected body exceeds ${limit / MIB} MiB` });
  const declared = Number(request.headers.get("content-length"));
  if (declared > limit) throw tooLarge();
  const reader = request.body?.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  if (reader) try {
    for (;;) {
      const next = await reader.read();
      if (next.done) break;
      size += next.value.byteLength;
      if (size > limit) { await reader.cancel(); throw tooLarge(); }
      chunks.push(next.value);
    }
  } finally { reader.releaseLock(); }
  const bytes = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.length; }
  if (options.optional && size === 0) return {};
  let value: unknown;
  try {
    value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes), (_key, v: unknown) => {
      if (typeof v === "number" && (!Number.isFinite(v) || (Number.isInteger(v) && !Number.isSafeInteger(v)))) throw new Error("unsafe numeric value");
      return v;
    });
  } catch { throw new GateRefusal(403, "policy-inspected body must be valid JSON with lossless numbers"); }
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new GateRefusal(403, "policy-inspected body must be an object");
  return value as Record<string, unknown>;
}

function ownsField(object: Record<string, unknown>, field: string): boolean {
  const parts = field.split("."); const key = parts.pop()!;
  for (const part of parts) { const next = object[part]; if (!next || typeof next !== "object") return false; object = next as Record<string, unknown>; }
  return Object.hasOwn(object, key);
}
function setField(object: Record<string, unknown>, field: string, value: unknown) {
  const parts = field.split(".");
  const key = parts.pop()!;
  for (const part of parts) object = (object[part] ??= {}) as Record<string, unknown>;
  object[key] = value;
}
function deleteField(object: Record<string, unknown>, field: string) {
  const parts = field.split("."); const key = parts.pop()!;
  for (const part of parts) { const next = object[part]; if (!next || typeof next !== "object") return; object = next as Record<string, unknown>; }
  delete object[key];
}

/** Web streams propagate demand and cancellation; identity and hop-by-hop
 * headers never cross from the caller to the trusted runtime connection. */
async function forward(request: Request, url: URL, identity: Record<string, string>, spec: HttpOperation, rewrittenBody?: string): Promise<Response> {
  const headers = new Headers(identity);
  headers.set("accept-encoding", "identity");
  for (const name of ["content-type", "accept", "if-match", "if-none-match", "last-event-id", "range"]) {
    const value = request.headers.get(name); if (value) headers.set(name, value);
  }
  if (rewrittenBody === undefined && request.headers.has("content-length")) headers.set("content-length", request.headers.get("content-length")!);
  if (rewrittenBody !== undefined) headers.set("content-type", "application/json");
  return proxyRuntimeResponse(request.signal, spec.transfer === "sse", signal => fetch(url, {
    ...(spec.operationId === "blobs/compose" ? { dispatcher: composeDispatcher } : {}),
    method: request.method, headers, body: rewrittenBody ?? request.body, signal, redirect: "error", duplex: "half",
  } as RequestInit));
}

/** Both the resource API and browser transcript stream renew their membership and visibility
 * checks on reconnect. Disconnects also cancel the upstream body, including a parked follow. */
export async function proxyRuntimeResponse(
  signal: AbortSignal,
  watch: boolean,
  open: (signal: AbortSignal) => Promise<Response>,
): Promise<Response> {
  const abort = new AbortController();
  const cancel = () => abort.abort();
  signal.addEventListener("abort", cancel, { once: true });
  if (signal.aborted) cancel();
  const watchExpiry = watch ? new DOMException("Watch expired", "AbortError") : undefined;
  const timer = watchExpiry && setTimeout(() => abort.abort(watchExpiry), 60_000);
  const cleanup = () => { if (timer) clearTimeout(timer); signal.removeEventListener("abort", cancel); };
  try {
    const upstream = await open(abort.signal);
    const outputHeaders = new Headers({ "x-lightspeed-contract-revision": HTTP_CONTRACT_REVISION });
    for (const name of ["content-type", "content-length", "cache-control", "etag", "content-disposition", "retry-after", "content-range", "accept-ranges"]) {
      const value = upstream.headers.get(name); if (value) outputHeaders.set(name, value);
    }
    if (watch) { outputHeaders.set("cache-control", "no-store"); outputHeaders.set("x-accel-buffering", "no"); }
    if (!upstream.body) { cleanup(); return new Response(null, { status: upstream.status, headers: outputHeaders }); }
    const reader = upstream.body.getReader();
    const body = new ReadableStream<Uint8Array>({
      async pull(controller) {
        try { const next = await reader.read(); if (next.done) { cleanup(); reader.releaseLock(); controller.close(); } else controller.enqueue(next.value); }
        catch (error) {
          cleanup();
          reader.releaseLock();
          // Scheduled rotation ends an established watch so the client reconnects for fresh admission.
          if (watchExpiry && error === watchExpiry && upstream.ok) controller.close();
          else { controller.error(error); cancel(); }
        }
      },
      async cancel() { cancel(); cleanup(); await reader.cancel().catch(() => {}); reader.releaseLock(); },
    });
    return new Response(body, { status: upstream.status, headers: outputHeaders });
  } catch (error) { cancel(); cleanup(); throw error; }
}

async function nativeOperation(ctx: AppContext, c: ApiContext, operation: string, connection: ConnectionResponse): Promise<Response> {
  const auth = getAuth(c);
  const client = deploymentClient(ctx.env);
  if (operation === "initialize") {
    const principal = auth.principal;
    const admitted = await listOrganizationsForPrincipal(ctx, auth);
    const named = await withOwnerNames(ctx.db, admitted.map(access => access.organization));
    const organizations = admitted.map(({ role }, index) => ({ id: named[index]!.id, name: named[index]!.name, role }));
    const selected = auth.credential.restrictions.universeIds;
    const defaultUniverse = selected?.length === 1 && await universeForRequest(ctx, c, selected[0]!) ? selected[0] : undefined;
    const { email: _, ...identity } = principalIdentity(principal);
    const platform: PlatformConnectionDetails = { principal: { ...identity, platformAdmin: principal.platformAdmin, deploymentActions: principalDeploymentActions(principal) }, credential: { kind: auth.credential.kind, id: auth.credential.id }, organizations, restrictions: auth.credential.restrictions };
    return c.json({ ...connection, defaultUniverse, runtime: "platform", caller: { single: false }, platform });
  }
  if (operation === "deployment/environment-providers/delete") {
    if (!administersDeployment(auth, "configureDeployment")) throw new GateRefusal(403, "deployment permission required: configureDeployment");
    enforceRestrictions(auth, { operation, write: true });
    return c.json(await deleteEnvironmentProvider(ctx, c.req.param("providerId")!));
  }
  if (operation === "deployment/vaults/delete") {
    if (!administersSharedVaults(auth)) throw new GateRefusal(403, "deployment permission required: manageVaults");
    enforceRestrictions(auth, { operation, write: true });
    return c.json(await deleteSharedVault(ctx, auth, c.req.param("vault")!));
  }
  if (operation === "deployment/universes/create") return problem(c, 400, "invalidRequest", "Create through /api/v1/platform/organizations/{organizationId}/universes to select an organization and initial Owner");
  if (operation === "deployment/universes/list") {
    const query = new URL(c.req.url).searchParams;
    if ([...query.keys()].some(key => key !== "metadata") || query.getAll("metadata").length > 1) return problem(c, 400, "invalidRequest", "unsupported universe list query");
    let metadata: Record<string, string> | undefined;
    if (query.has("metadata")) {
      try { const value: unknown = JSON.parse(query.get("metadata")!); if (!value || typeof value !== "object" || Array.isArray(value) || Object.values(value).some(entry => typeof entry !== "string")) throw new Error(); metadata = value as Record<string, string>; }
      catch { return problem(c, 400, "invalidRequest", "metadata must be a JSON string map"); }
    }
    const listed = await client.call("deployment/universes/list", metadata ? { metadata } : {});
    const allowed = new Set((await listUniverseAccesses(ctx, auth)).map(access => access.universe.lightspeedUniverseId));
    return c.json({ universes: (listed.universes ?? []).filter(universe => allowed.has(universe.universeId)) });
  }
  const access = await universeForRequest(ctx, c, c.req.param("universe") ?? "", operation === "deployment/universes/delete");
  if (!access) throw new GateRefusal(404, "universe not found");
  enforceRestrictions(auth, { operation, organizationId: access.organization.id, universeId: access.universe.lightspeedUniverseId, write: operation !== "deployment/universes/read" });
  if (operation === "deployment/universes/read") return c.json(await client.call(operation, { universe: access.universe.lightspeedUniverseId }));
  if (operation === "deployment/universes/delete") return c.json(await deleteManagedUniverse(ctx, access));
  const body = await policyBody(c.req.raw);
  if (operation === "deployment/universes/handle/put") {
    if (typeof body.handle !== "string" || Object.keys(body).some(key => key !== "handle")) return problem(c, 400, "invalidRequest", "expected handle");
    return c.json((await renameManagedUniverse(ctx, access, body.handle)).result);
  }
  if (operation === "deployment/universes/configuration/put") {
    if (Object.keys(body).some(key => !["displayName", "metadata", "protected"].includes(key)) || (body.displayName !== undefined && typeof body.displayName !== "string") || (body.protected !== undefined && typeof body.protected !== "boolean") || (body.metadata !== undefined && (!body.metadata || typeof body.metadata !== "object" || Array.isArray(body.metadata) || Object.values(body.metadata).some(value => typeof value !== "string")))) return problem(c, 400, "invalidRequest", "expected universe displayName, metadata and protection settings");
    await updateUniverseLifecycle(ctx, access, { ...(body.displayName !== undefined ? { name: body.displayName as string } : {}), ...(body.protected !== undefined ? { protected: body.protected as boolean } : {}), ...(body.metadata !== undefined ? { metadata: body.metadata as Record<string, string> } : {}) }, operation);
    return c.json(await client.call("deployment/universes/read", { universe: access.universe.lightspeedUniverseId }));
  }
  if (operation === "deployment/universes/expiry/put") {
    if (!Object.hasOwn(body, "expiresAtMs") || Object.keys(body).some(key => key !== "expiresAtMs") || (body.expiresAtMs !== null && (!Number.isSafeInteger(body.expiresAtMs) || (body.expiresAtMs as number) < 0))) return problem(c, 400, "invalidRequest", "expected nullable expiresAtMs");
    await updateUniverseLifecycle(ctx, access, { expiresAtMs: body.expiresAtMs as number | null }, operation);
    return c.json(await client.call("deployment/universes/read", { universe: access.universe.lightspeedUniverseId }));
  }
  throw new GateRefusal(404, "native operation not found");
}
