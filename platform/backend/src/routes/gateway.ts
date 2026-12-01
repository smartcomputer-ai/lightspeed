import { deploymentClient, universeClient, GateRefusal } from "../runtime-client.js";
import { Hono } from "hono";
import { proxyRuntimeResponse } from "../runtime-http.js";
import { z } from "zod";
import { bodyLimit } from "hono/body-limit";
import {
  LightspeedClient,
  LightspeedApiError,
  type AgentProfileInput,
  type CredentialFlowStatusResponse,
  type CredentialGrantImportParams,
  type CredentialGrantPutParams,
  type CredentialGrantView,
  type CredentialGitHubInstallationGrantParams,
  type CredentialGitHubInstallationListParams,
  type CredentialGrantListParams,
  type CredentialProviderCreateParams,
  type EnvironmentCreateParams,
  type EnvironmentExternalCreateParams,
  type EnvironmentListParams,
  type EnvironmentRegisteredPutParams,
  type EnvironmentRegistrationKeyCreateParams,
  type EnvironmentRegistrationKeyUpdateParams,
  type McpServerInput,
  type McpServerAuthDiscoverParams,
  type McpServerToolsDiscoverParams,
  type McpServerView,
  type ModelListParams,
  type ProfileSource,
  type SessionConfigPutParams,
} from "@lightspeed-ai/sdk";
import { schema } from "@lightspeed-ai/platform-db";
import {
  MAX_ATTACHMENT_BYTES,
  MAX_DICTATION_AUDIO_BYTES,
  attachmentUploadSchema,
  externalSessionEngineSchema,
  chosenKeyIdSchema,
  keyIdConflictMessage,
  messageInputItems,
  messageRunConfig,
  modelDefaultsPutSchema,
  sessionMessageSchema,
  sessionSteerSchema,
  slugify,
  transcriptionStartSchema,
  transcriptionUploadSchema,
  workspaceCreateSchema,
  workspaceRenameSchema,
  DEFAULT_WORKSPACE_UPLOAD_LIMITS,
  workspaceUploadSchemaFor,
  workspaceUploadBodyBytes,
  formatUploadBytes,
  prepareWorkspaceUpload,
  workspaceDownload,
  workspaceEntryDeleteSchema,
  workspaceEntryRenameSchema,
  renameWorkspaceEntry,
  workspaceEntryMoveSchema,
  moveWorkspaceEntry,
  removeWorkspaceEntry,
  workspaceEntriesDeleteSchema,
  workspaceEntriesMoveSchema,
  removeWorkspaceEntries,
  moveWorkspaceEntries,
} from "@lightspeed-ai/platform-shared";
import type { AppContext, ApiVariables } from "../context.js";
import { parseBody, withApiErrors } from "../http.js";
import { universeForRequest } from "./universes.js";
import {
  asManifest,
  removeFile,
  setFile,
  VfsPathError,
  type VfsManifest,
} from "../vfs.js";

/// Loose validation only (id present and path-consistent): the gateway is
/// the validator of record for profile documents.
const profileDocumentSchema = z
  .object({ profileId: z.string().min(1) })
  .catchall(z.unknown());

/// One of text or base64 content; `expectedRevision` is the workspace
/// revision the editor loaded — a stale save gets a 409, not a clobber.
/// Fresh workspaces sit at revision 0 (engine truth), so 0 is valid.
const filePutSchema = z
  .object({
    contentText: z.string().optional(),
    contentBase64: z.string().optional(),
    mediaType: z.string().min(1).optional(),
    expectedRevision: z.number().int().min(0),
  })
  .refine((v) => (v.contentText === undefined) !== (v.contentBase64 === undefined), {
    message: "exactly one of contentText or contentBase64 is required",
  });

const looseDocumentSchema = z.object({}).catchall(z.unknown());

const profileSourceSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("named"), profileId: z.string().min(1) }),
  z.object({
    kind: z.literal("inline"),
    profile: looseDocumentSchema,
  }),
]);

/// Descriptive session metadata. Lightspeed enforces the byte bounds and
/// the reserved prefix; the schema only keeps the shape honest.
const metadataSchema = z.record(z.string().min(1).max(64), z.string().min(1).max(256));

const sessionCreateFields = z.strictObject({
  displayName: z.string().trim().min(1).max(200).optional(),
  metadata: metadataSchema.optional(),
  deleteAfterCloseMs: z.number().int().positive().nullable().optional(),
  /// A session starts unshared; an operator may start prepared team work
  /// shared with the universe.
  access: z.object({ visibility: z.enum(["universe", "restricted"]) }).strict().optional(),
});

export const sessionCreateSchema = z.union([
  sessionCreateFields.extend({ profile: profileSourceSchema }),
  sessionCreateFields.extend({ engine: externalSessionEngineSchema }),
]);

/// Put replaces the whole map; an empty map clears it.
const sessionMetadataPutSchema = z.object({
  metadata: metadataSchema.default({}),
});

/// `?metadata=key` or `?metadata=key=value`, repeatable. An empty value means
/// the session must carry the key; a non-empty value is an exact match.
function metadataQueryFilter(values: string[] | undefined): Record<string, string> {
  const filter: Record<string, string> = {};
  for (const raw of values ?? []) {
    const at = raw.indexOf("=");
    const key = (at < 0 ? raw : raw.slice(0, at)).trim();
    if (!key) continue;
    filter[key] = at < 0 ? "" : raw.slice(at + 1).trim();
  }
  return filter;
}

/// A yes/no list filter: `true` or `false`; anything else does not filter.
function booleanQuery(value: string | undefined): boolean | undefined {
  return value === "true" ? true : value === "false" ? false : undefined;
}

const sessionConfigPutSchema = z.object({
  config: looseDocumentSchema,
  expectedConfigRevision: z.number().int().min(0),
});

const sessionCloseSchema = z.object({
  force: z.boolean().optional(),
});

const sessionRetentionPutSchema = z.object({
  deleteAfterCloseMs: z.number().int().positive().nullable(),
});

const sessionInstructionsPutSchema = z.object({
  text: z.string().max(1_000_000).nullable(),
});

/// Text replacements for active user messages or tool results, by context
/// entry id. The runtime refuses them during an active run.
const sessionContextReplaceSchema = z.object({
  entries: z
    .array(z.object({
      entryId: z.string().regex(/^item_[0-9]+$/),
      text: z.string().min(1).max(1_000_000),
    }).strict())
    .min(1)
    .max(100),
}).strict();

const environmentIdlePolicySchema = z.object({
  pauseAfterMs: z.number().int().positive().optional(),
  suspendAfterMs: z.number().int().positive().optional(),
  stopAfterMs: z.number().int().positive().optional(),
  closeAfterMs: z.number().int().positive().optional(),
});

const environmentCreateSchema = z.object({
  requestId: z.string().trim().min(1).max(200),
  providerId: z.string().trim().min(1).max(200),
  templateId: z.string().trim().min(1).max(200),
  displayName: z.string().trim().min(1).max(200).optional(),
  metadata: z.record(z.string(), z.string()).optional(),
  idle: environmentIdlePolicySchema.optional(),
});

const environmentUpdateSchema = z.object({
  displayName: z.string().trim().min(1).max(200).nullable().optional(),
  metadata: z.record(z.string(), z.string()).optional(),
});

/// `GET /environments` query: one page of `environments/list`.
const environmentListQuerySchema = z.object({
  providerId: z.string().trim().min(1).optional(),
  registrationKeyId: z.string().trim().min(1).optional(),
  state: z.enum(["provisioning", "open", "closing", "closed", "failed"]).optional(),
  includeClosed: z.enum(["true", "false"]).optional(),
  limit: z.coerce.number().int().min(1).max(500).optional(),
  after: z.string().trim().min(1).optional(),
});

const environmentIngressPutSchema = z.object({
  enabled: z.boolean(),
});

const environmentPowerPutSchema = z.object({
  power: z.enum(["running", "paused", "suspended", "stopped"]),
});

const environmentCredentialBindSchema = z.object({
  envName: z
    .string()
    .trim()
    .regex(/^[A-Za-z_][A-Za-z0-9_]{0,127}$/, "invalid environment variable name"),
  source: z.discriminatedUnion("type", [
    z.object({ type: z.literal("authGrant"), grantId: z.string().trim().min(1) }),
    z.object({
      type: z.literal("authProviderCredential"),
      providerId: z.string().trim().min(1),
    }),
  ]),
});

const externalEnvironmentCreateSchema = z.object({
  endpoint: z
    .string()
    .trim()
    .max(2048)
    .regex(/^(wss?:\/\/|unix:\/\/\/)[^\s]+$/, "endpoint must be a ws://, wss:// or unix:// URL"),
  displayName: z.string().trim().min(1).max(200).optional(),
});

/// A fixed machine declared as an environment before its daemon registers.
/// The id, the key and the registration name cannot change afterwards.
const registeredEnvironmentPutSchema = z.object({
  environmentId: z.string().trim().min(1).max(200),
  registrationKeyId: z.string().trim().min(1).max(200),
  name: z.string().trim().min(1).max(128),
  displayName: z.string().trim().min(1).max(200).optional(),
  metadata: z.record(z.string(), z.string()).optional(),
});

/// Registration-key policy as the Environments page submits it. Identity
/// mode is the key's policy; daemons never choose it.
const registrationKeySettingsSchema = z.object({
  displayName: z.string().trim().min(1).max(128),
  declaredOnly: z.boolean().optional(),
  maxActiveEnvironments: z.number().int().min(1).optional(),
  ephemeralDisconnectGraceMs: z.number().int().min(1).optional(),
  offlineCloseAfterMs: z.number().int().min(1).optional(),
  expiresAtMs: z.number().int().min(0).optional(),
});
const registrationKeyCreateSchema = registrationKeySettingsSchema.extend({
  identityMode: z.enum(["persistent", "ephemeral"]),
  /// Absent has the runtime allocate one. Create only: an id never changes.
  registrationKeyId: chosenKeyIdSchema.optional(),
});

const registrationKeyRevokeSchema = z.object({
  closeEnvironments: z.boolean().optional(),
});

/// Stable, id-safe request id for an external environment endpoint.
export function externalEnvironmentRequestId(endpoint: string): string {
  const handle = endpoint
    .replace(/^wss?:\/\//, "")
    .replace(/\/+$/, "")
    .replace(/[^A-Za-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 100);
  return `external-${handle || "envd"}`;
}

/// One configured request header, the engine's `RequestHeader`: a plain value
/// every reader of its owner sees, or the token credential whose value the
/// runtime attaches to its own request. The engine validates names and refuses
/// a plain value under a name that carries a secret.
const requestHeaderSchema = z.discriminatedUnion("type", [
  z.object({ type: z.literal("literal"), value: z.string().max(4096) }),
  z.object({ type: z.literal("credential"), grantId: z.string().trim().min(1).max(200) }),
]);

export const modelEndpointSchema = z.object({
  baseUrl: z.string().trim().url(),
  headers: z.record(z.string().trim().min(1).max(128), requestHeaderSchema).optional(),
  apiKinds: z
    .array(z.enum(["openai:responses", "openai:completions", "openai:audio-transcriptions"]))
    .min(1)
    .refine((kinds) => new Set(kinds).size === kinds.length, "API kinds must be unique"),
});

const modelKeyPutSchema = z
  .object({
    provider: z.string().trim().regex(/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/),
    credential: z.string().min(1).optional(),
    endpoint: modelEndpointSchema.optional(),
    displayName: z.string().trim().min(1).max(200).optional(),
    replace: z.boolean().optional(),
  })
  .refine(
    ({ provider, endpoint }) => provider === "openai" || provider === "anthropic" || endpoint,
    "custom model providers require an endpoint",
  )
  .refine(
    ({ provider, endpoint }) => provider !== "anthropic" || !endpoint,
    "Anthropic-compatible endpoint overrides are not supported",
  )
  .refine(
    ({ credential, endpoint }) => Boolean(credential || endpoint),
    "a model provider requires a credential or endpoint",
  );

/// Secret values are accepted only on these write-only creation paths. The
/// engine encrypts them before persistence and all read routes return metadata
/// and stable handles only.
const providerCredentialCreateSchema = z.object({
  providerId: z.enum(["openai", "anthropic"]),
  displayName: z.string().trim().min(1).max(200).optional(),
  credential: z.string().min(1),
});

const tokenGrantCreateSchema = z.object({
  grantId: z.string().trim().min(1).optional(),
  displayName: z.string().trim().min(1).max(200).optional(),
  subjectHint: z.string().trim().min(1).max(200).optional(),
  exposure: z.enum(["brokered", "retrievable"]).default("brokered"),
  token: z.string().min(1),
});

/// Register an existing GitHub App by its numeric id and private key. The
/// PEM is forwarded once to the engine, encrypted there, and never read back.
const gitHubAppCreateSchema = z.object({
  providerId: z.string().trim().min(1).max(128).optional(),
  displayName: z.string().trim().min(1).max(200).optional(),
  appId: z.string().trim().regex(/^[0-9]+$/, "GitHub App ID must be numeric"),
  apiBaseUrl: z.string().trim().url().optional(),
  privateKey: z.string().min(1),
});

const gitHubInstallationGrantSchema = z.object({
  displayName: z.string().trim().min(1).max(200).optional(),
});

const environmentSecretCreateSchema = z.object({
  grantId: z.string().trim().min(1).optional(),
  displayName: z.string().trim().min(1).max(200).optional(),
  value: z
    .string()
    .min(1)
    .max(1_000_000)
    .refine((value) => !value.includes("\0"), "environment secrets cannot contain NUL bytes"),
});

export const ENVIRONMENT_SECRET_PROVIDER_ID = "environment-secret";

/// A new value for an existing token credential or environment secret; both
/// are token grants underneath, so environment-secret limits apply to either.
const credentialReplaceSchema = z.object({
  value: z
    .string()
    .min(1)
    .max(1_000_000)
    .refine((value) => !value.includes("\0"), "credential values cannot contain NUL bytes"),
  expiresAtMs: z.number().int().nonnegative().optional(),
});

/// Replacing a credential's value declares the credential again as it is,
/// with the new token: its settings are carried over, the old token's expiry
/// is not.
export function credentialReplaceParams(
  current: CredentialGrantView,
  input: z.infer<typeof credentialReplaceSchema>,
): CredentialGrantPutParams {
  return {
    grantId: current.grantId,
    providerId: current.providerId,
    exposure: current.exposure,
    token: input.value,
    ...(current.displayName == null ? {} : { displayName: current.displayName }),
    ...(current.subjectHint == null ? {} : { subjectHint: current.subjectHint }),
    ...(current.scopes?.length ? { scopes: current.scopes } : {}),
    ...(current.audience == null ? {} : { audience: current.audience }),
    ...(current.metadata == null ? {} : { metadata: current.metadata }),
    ...(input.expiresAtMs === undefined ? {} : { expiresAtMs: input.expiresAtMs }),
  };
}

/// An environment secret exists to be handed to the processes of a machine in
/// plain form, which the engine allows only for a retrievable credential.
export function environmentSecretGrantParams(
  input: z.infer<typeof environmentSecretCreateSchema>,
): CredentialGrantImportParams {
  return {
    grantId: input.grantId,
    providerId: ENVIRONMENT_SECRET_PROVIDER_ID,
    exposure: "retrievable",
    displayName: input.displayName,
    token: input.value,
  };
}

/// One text message = one run. `submissionId` is client-minted so a
/// retried POST (network flake) returns the original run instead of
/// starting a duplicate.
const interactionValueSchema = z.union([
  z.string(), z.number(), z.boolean(), z.array(z.string()),
]);

/// Responses to a session's open interactions (approvals and questions).
/// The engine validates `values` against each interaction's fields.
const sessionInteractionsRespondSchema = z.object({
  responses: z
    .array(
      z.object({
        interactionId: z.string().regex(/^interaction_[1-9][0-9]*$/),
        action: z.enum(["accept", "decline"]),
        values: z.record(z.string(), interactionValueSchema).optional(),
        note: z.string().trim().min(1).max(2_000).optional(),
      }),
    )
    .min(1)
    .max(64),
});

/// Loose validation (required identifiers only): the engine is the
/// validator of record for MCP server records, like profile documents.
const mcpServerDocumentSchema = z
  .object({
    serverId: z.string().min(1),
    serverUrl: z.string().min(1),
    defaultServerLabel: z.string().min(1),
    revision: z.number().int().min(0).optional(),
    createdAtMs: z.number().optional(),
    updatedAtMs: z.number().optional(),
  })
  .catchall(z.unknown());


const mcpOAuthFlowStartSchema = z.object({
  scopes: z.array(z.string().trim().min(1)).optional(),
  audience: z.string().trim().min(1).optional(),
});

const mcpServerAuthDiscoverSchema = z.object({
  serverUrl: z.string().trim().url(),
});

const mcpOAuthFlowCompleteSchema = z.object({
  expectedRevision: z.number().int().min(0),
});

export function gatewayRoutes(ctx: AppContext) {
  const app = new Hono<{ Variables: ApiVariables }>();
  // One set of limits for the body cap, the schema, and what the web is told.
  const uploadLimits = ctx.env.workspaceUploadLimits ?? DEFAULT_WORKSPACE_UPLOAD_LIMITS;
  const uploadSchema = workspaceUploadSchemaFor(uploadLimits);

  app.get("/:id/profiles", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("profiles/list", {});
      return c.json(response.profiles ?? []);
    });
  });

  app.get("/:id/profiles/:profileId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("profiles/read", {
        profileId: c.req.param("profileId"),
      });
      return c.json(response.profile);
    });
  });

  /// Create-or-replace. A `revision` field in the document (as loaded from
  /// GET) rides along as `expectedRevision` — a stale editor gets a 409
  /// instead of silently clobbering a concurrent edit.
  app.put("/:id/profiles/:profileId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, profileDocumentSchema);
    if (!body.ok) {
      return body.response;
    }
    if (body.data.profileId !== c.req.param("profileId")) {
      return c.json({ error: "profileId in document does not match URL" }, 400);
    }
    const { revision, createdAtMs, updatedAtMs, ...document } = body.data as {
      revision?: number;
      createdAtMs?: number;
      updatedAtMs?: number;
    } & Record<string, unknown>;
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("profiles/put", {
        profile: document as unknown as AgentProfileInput,
        expectedRevision: revision,
      });
      return c.json({ profile: response.profile });
    });
  });

  app.delete("/:id/profiles/:profileId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      await client.call("profiles/delete", { profileId: c.req.param("profileId") });
      return c.json({ ok: true });
    });
  });

  /// Paged session summaries, newest activity first (engine keyset
  /// paging). The filters mirror `session/list`: `closed`, `lifecycleControlled` and
  /// `subagent` are yes/no, absent lists both; `parent` lists direct
  /// sub-agents.
  app.get("/:id/sessions", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const cursor = c.req.query("cursor") ?? null;
    const limitRaw = Number(c.req.query("limit") ?? 50);
    const limit = Number.isFinite(limitRaw) ? Math.min(Math.max(1, limitRaw), 200) : 50;
    const closed = booleanQuery(c.req.query("closed"));
    const lifecycleControlled = booleanQuery(c.req.query("lifecycleControlled"));
    const subagent = booleanQuery(c.req.query("subagent"));
    const parent = c.req.query("parent") || null;
    const metadata = metadataQueryFilter(c.req.queries("metadata"));
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/list", {
        cursor,
        limit,
        ...(closed !== undefined ? { closed } : {}),
        ...(lifecycleControlled !== undefined ? { lifecycleControlled } : {}),
        ...(subagent !== undefined ? { subagent } : {}),
        ...(parent ? { parent } : {}),
        ...(Object.keys(metadata).length > 0 ? { metadata } : {}),
      });
      return c.json({
        sessions: response.sessions ?? [],
        nextCursor: response.nextCursor ?? null,
      });
    });
  });

  app.get("/:id/sessions/:sessionId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/read", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(response.session);
    });
  });

  app.post("/:id/sessions/:sessionId/context/compact", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("session/context/compact", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(response);
    });
  });

  /// Repair rejected context: replace active entries' content with text, in
  /// place. Original events and blobs stay in retained history.
  app.post("/:id/sessions/:sessionId/context/replace", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, sessionContextReplaceSchema);
    if (!body.ok) return body.response;
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("session/context/replace", {
        sessionId: c.req.param("sessionId"),
        entries: body.data.entries.map(({ entryId, text }) => ({ entryId, item: { type: "text" as const, text } })),
      });
      return c.json(response);
    });
  });

  /// Closing is a lifecycle transition that retains session history.
  /// `force=true` also cancels active/queued work.
  app.post("/:id/sessions/:sessionId/close", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionCloseSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/close", {
        sessionId: c.req.param("sessionId"),
        force: body.data.force ?? false,
      });
      const current = await client.call("session/read", {
        sessionId: response.session.id,
      });
      return c.json(current.session);
    });
  });

  /// A new execution for an open session whose last one stopped, from its log.
  app.post("/:id/sessions/:sessionId/restart", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/restart", {
        sessionId: c.req.param("sessionId"),
      });
      const current = await client.call("session/read", {
        sessionId: response.session.id,
      });
      return c.json(current.session);
    });
  });

  /// Soft deletion hides retained history and is accepted by Lightspeed only
  /// after the selected sessions are closed. Non-cascade deletion requires a
  /// leaf; cascade includes delegated children.
  app.delete("/:id/sessions/:sessionId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/delete", {
        sessionId: c.req.param("sessionId"),
        softDelete: true,
        cascade: c.req.query("cascade") === "true",
      });
      return c.json(response.session);
    });
  });

  app.get("/:id/sessions/:sessionId/follow", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const raw = c.req.queries("after");
    const after = raw ? Number(raw[0]) : undefined;
    if (raw && (raw.length !== 1 || !/^\d+$/.test(raw[0]!) || !Number.isSafeInteger(after))) {
      return c.json({ error: "Invalid event cursor" }, 400);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      return proxyRuntimeResponse(c.req.raw.signal, true, signal => client.openFollowSession({
        sessionId: c.req.param("sessionId"),
        ...(after === undefined ? {} : { after }),
      }, { signal }));
    });
  });

  /// Event-log page for the transcript. `after` is the numeric cursor seq
  /// from the previous page; `waitMs` long-polls at the engine (clamped
  /// to 30s) so the web tail follows live sessions without spinning.
  app.get("/:id/sessions/:sessionId/events", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const direction = c.req.query("direction") ?? "forward";
    const beforeRaw = c.req.query("before");
    const before = beforeRaw === undefined ? null : Number(beforeRaw);
    const afterRaw = c.req.query("after");
    const after = afterRaw === undefined ? null : Number(afterRaw);
    const limit = Number(c.req.query("limit") ?? 200);
    const waitMs = Number(c.req.query("waitMs") ?? 0);
    if (!["forward", "backward"].includes(direction) ||
        (before !== null && (!Number.isSafeInteger(before) || before <= 0)) ||
        (after !== null && (!Number.isSafeInteger(after) || after < 0)) ||
        !Number.isSafeInteger(limit) || limit <= 0 ||
        !Number.isSafeInteger(waitMs) || waitMs < 0 ||
        (direction === "backward" && (after !== null || waitMs > 0)) ||
        (direction === "forward" && before !== null)) {
      return c.json({ error: "Invalid event pagination parameters" }, 400);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/events/read", {
        sessionId: c.req.param("sessionId"),
        direction: direction as "forward" | "backward",
        before: before === null ? null : { seq: before },
        after: after === null ? null : { seq: after },
        limit: Math.min(limit, 500),
        waitMs: Math.min(waitMs, 30_000),
      });
      return c.json(response);
    });
  });

  /// New session from the web (no chat binding involved). The engine
  /// mints the session id; the response is the full session view.
  app.post("/:id/sessions", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    const input = body.data;
    if (input.access?.visibility === "universe" && !access.actions.has("configureSession")) {
      return c.json({ error: "universe permission required to start shared work: configureSession" }, 403);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/start", {
        ...(input.displayName ? { displayName: input.displayName } : {}),
        ...(input.metadata && Object.keys(input.metadata).length > 0
          ? { metadata: input.metadata }
          : {}),
        ...(input.deleteAfterCloseMs !== undefined
          ? { deleteAfterCloseMs: input.deleteAfterCloseMs }
          : {}),
        ...("engine" in input ? { engine: input.engine } : { profile: input.profile as ProfileSource }),
        ...(input.access ? { access: input.access } : {}),
      });
      const current = await client.call("session/read", {
        sessionId: response.session.id,
      });
      return c.json(current.session);
    });
  });

  /// Shares an unshared root session with the universe, one way. The member
  /// gate lets only its creator or an admin do it.
  app.post("/:id/sessions/:sessionId/share", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("session/share", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(response);
    });
  });

  /// Retention belongs to the root session. Null keeps the tree until an
  /// operator deletes it; a positive duration schedules deletion after close.
  app.put("/:id/sessions/:sessionId/retention", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionRetentionPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      await client.call("session/retention/put", {
        sessionId: c.req.param("sessionId"),
        deleteAfterCloseMs: body.data.deleteAfterCloseMs,
      });
      const current = await client.call("session/read", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(current.session);
    });
  });

  /// Metadata is a complete map: put replaces, an empty map clears. The
  /// engine validates the bounds and rejects reserved keys.
  app.put("/:id/sessions/:sessionId/metadata", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionMetadataPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      await client.call("session/metadata/put", {
        sessionId: c.req.param("sessionId"),
        metadata: body.data.metadata,
      });
      const current = await client.call("session/read", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(current.session);
    });
  });

  // The agent may start to answer this request. Only discover options when
  // someone opens the picker.
  app.post("/:id/sessions/:sessionId/config/options", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      return c.json(await client.call("session/config/options", { sessionId: c.req.param("sessionId") }));
    });
  });

  /// Session config is a sparse whole document with optimistic concurrency.
  app.put("/:id/sessions/:sessionId/config", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionConfigPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/config/put", {
        sessionId: c.req.param("sessionId"),
        config: body.data.config as SessionConfigPutParams["config"],
        expectedConfigRevision: body.data.expectedConfigRevision,
      });
      const current = await client.call("session/read", {
        sessionId: response.session.id,
      });
      return c.json(current.session);
    });
  });

  /// Session-local custom instructions use the engine's managed profile
  /// instruction source. This deliberately delegates reconciliation to an
  /// instruction-only inline profile apply; raw context edits would not
  /// preserve the default/profile/VFS fallback invariants.
  app.get("/:id/sessions/:sessionId/instructions", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/read", {
        sessionId: c.req.param("sessionId"),
      });
      const active = (response.session.activeContext.entries ?? [])
        .filter((entry) => entry.kind.type === "instructions")
        .map((entry) => ({
          key: entry.key ?? null,
          blobRef: entry.content.blobRef,
          preview: entry.preview ?? null,
        }));
      const custom = active.find((entry) => entry.key === "instructions.050.profile");
      let text: string | null = null;
      if (custom) {
        const blob = await client.call("blobs/read", { blobRef: custom.blobRef });
        text = Buffer.from(blob).toString("utf8");
      }
      return c.json({
        text,
        contextRevision: response.session.activeContext.revision,
        active,
      });
    });
  });

  app.put("/:id/sessions/:sessionId/instructions", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionInstructionsPutSchema);
    if (!body.ok) {
      return body.response;
    }
    const text = body.data.text?.trim() ? body.data.text : null;
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/profiles/apply", {
        sessionId: c.req.param("sessionId"),
        profile: {
          kind: "inline",
          profile: text
            ? { instructions: { type: "text", text } }
            : {},
        },
      });
      return c.json(response.session);
    });
  });

  app.post("/:id/sessions/:sessionId/environments/:environmentId/activate", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/environments/activate", {
        sessionId: c.req.param("sessionId"),
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response.session);
    });
  });

  app.post("/:id/sessions/:sessionId/environments/deactivate", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/environments/deactivate", {
        sessionId: c.req.param("sessionId"),
      });
      return c.json(response.session);
    });
  });

  /// One user message → one run from input items: its attachments as media
  /// items, then its text. Per-message model options ride the run as
  /// overrides. Returns the accepted run immediately (`running`, or `queued`
  /// behind an active run) — replies land in the event log, which the web
  /// follows via the long-poll tail. No server-side await: runs can take
  /// minutes and an HTTP request must not.
  app.post("/:id/sessions/:sessionId/messages", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionMessageSchema);
    if (!body.ok) {
      return body.response;
    }
    const input = body.data;
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const config = messageRunConfig(input.options);
      const response = await client.call("session/runs/start", {
        sessionId: c.req.param("sessionId"),
        source: {
          type: "input" as const,
          items: messageInputItems(input.text, input.attachments, `user:${c.get("session").user.id}`),
        },
        submissionId: input.submissionId,
        ...(config ? { config } : {}),
      });
      const run = response.run;
      return c.json({ run: { id: run.id, status: run.status } });
    });
  });

  app.get("/:id/sessions/:sessionId/runs/:runId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("session/runs/read", {
        sessionId: c.req.param("sessionId"),
        runId: c.req.param("runId"),
      });
      return c.json(response.run);
    });
  });

  /// Cancel a queued or active run. Returns the run's projected state right
  /// after the cancel was admitted (`cancelling` for an active run,
  /// `cancelled` for a queued one); the terminal event arrives on the tail.
  app.post("/:id/sessions/:sessionId/runs/:runId/cancel", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/runs/cancel", {
        sessionId: c.req.param("sessionId"),
        runId: c.req.param("runId"),
      });
      const run = response.run;
      return c.json({ run: { id: run.id, status: run.status, startedAtMs: run.startedAtMs } });
    });
  });

  /// Steer the active run: the text and attachments are admitted into the
  /// run and reach the model at its next turn boundary without interrupting
  /// the in-flight turn. Rejected for queued, cancelling, or finished runs.
  app.post("/:id/sessions/:sessionId/runs/:runId/steer", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionSteerSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const runId = c.req.param("runId");
      try {
        const response = await client.call("session/runs/steer", {
          sessionId: c.req.param("sessionId"),
          runId,
          items: messageInputItems(body.data.text, body.data.attachments, `user:${c.get("session").user.id}`),
          ...(body.data.submissionId ? { submissionId: body.data.submissionId } : {}),
        });
        const run = response.run;
        return c.json({
          steeringId: response.steeringId,
          run: { id: run.id, status: run.status },
        });
      } catch (error) {
        // The runtime has one rejection kind for both pre-submit checks and
        // admission waits. Only these pre-submit failures prove no steering
        // was sent. In particular, "run ended before steering reached it"
        // can follow submission and must retain the uncertain-outcome UI.
        if (error instanceof LightspeedApiError && error.kind === "rejected"
          && (error.message === `run is already terminal: ${runId}`
            || error.message === `run is not accepting steering: ${runId}`)) {
          return c.json({ error: error.message, kind: "steering_not_submitted" }, 409);
        }
        throw error;
      }
    });
  });

  app.post("/:id/sessions/:sessionId/interactions/respond", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, sessionInteractionsRespondSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("session/interactions/respond", {
        sessionId: c.req.param("sessionId"),
        responses: body.data.responses,
      });
      return c.json(response);
    });
  });

  app.get("/:id/workspaces", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("vfs/workspaces/list", {});
      return c.json(response.workspaces ?? []);
    });
  });

  /// MCP server catalog (the U5a page + the profile editor's picker).
  app.get("/:id/mcp-servers", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("mcp/servers/list", {});
      return c.json(response.servers ?? []);
    });
  });

  /// Live inventory from the configured server. The runtime resolves the
  /// server's current credential and deliberately does not persist the result.
  app.post("/:id/mcp-servers/:serverId/tools/discover", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: McpServerToolsDiscoverParams = {
        serverId: c.req.param("serverId"),
      };
      const response = await client.call("mcp/servers/tools/discover", params);
      return c.json(response);
    });
  });

  /// Advisory auth discovery for the add-server flow. An empty OAuth result
  /// does not classify the server as public; it only means the standard
  /// protected-resource document was not found and the user must choose.
  app.post("/:id/mcp-servers/discover-auth", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, mcpServerAuthDiscoverSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: McpServerAuthDiscoverParams = body.data;
      const response = await client.call("mcp/servers/auth/discover", params);
      return c.json(response);
    });
  });

  /// Composer attachments upload as content-addressed blobs before the
  /// message is sent, so sending is instant; an unsent upload is collected by
  /// the ordinary blob grace period. Type and per-API limits are checked at
  /// pick time in the browser and again by the runtime on admission.
  app.post("/:id/attachments", bodyLimit({ maxSize: 16 * 1024 * 1024 }), async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, attachmentUploadSchema);
    if (!body.ok) return body.response;
    if (Buffer.from(body.data.bytesBase64, "base64").length > MAX_ATTACHMENT_BYTES) {
      return c.json({ error: "Attachment exceeds the 10 MiB limit." }, 413);
    }
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("blobs/put", { blobs: [body.data] });
      return c.json(response);
    });
  });

  app.post("/:id/transcriptions/audio", bodyLimit({ maxSize: 36 * 1024 * 1024 }), async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, transcriptionUploadSchema);
    if (!body.ok) return body.response;
    if (Buffer.from(body.data.bytesBase64, "base64").length > MAX_DICTATION_AUDIO_BYTES) {
      return c.json({ error: "Recording exceeds the 25 MiB limit." }, 413);
    }
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("blobs/put", { blobs: [body.data] });
      return c.json(response);
    });
  });
  app.post("/:id/transcriptions", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, transcriptionStartSchema);
    if (!body.ok) return body.response;
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("transcriptions/start", body.data);
      return c.json(response.transcription);
    });
  });
  app.get("/:id/transcriptions/:transcriptionId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("transcriptions/read", { transcriptionId: c.req.param("transcriptionId") });
      return c.json(response.transcription);
    });
  });
  app.post("/:id/transcriptions/:transcriptionId/cancel", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("transcriptions/cancel", { transcriptionId: c.req.param("transcriptionId") });
      return c.json(response.transcription);
    });
  });

  app.get("/:id/models/defaults", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("models/defaults/read", {});
      return c.json(response.defaults);
    });
  });

  app.put("/:id/models/defaults", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    const body = await parseBody(c, modelDefaultsPutSchema);
    if (!body.ok) return body.response;
    return withApiErrors(c, async () => {
      const response = await universeClient(ctx.env, access.universe, access.caller).call("models/defaults/put", body.data);
      return c.json(response.defaults);
    });
  });

  /// Provider-discovered routes for agent and speech model pickers.
  /// Lightspeed owns credential injection and sanitizes per-provider errors.
  app.get("/:id/models", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: ModelListParams = { selectableOnly: true };
      const response = await client.call("models/list", params);
      return c.json(response);
    });
  });

  /// Non-secret active grant metadata for universe MCP-server credential selection.
  app.get("/:id/credential-grants", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: CredentialGrantListParams = { status: "active" };
      const response = await client.call("credentials/grants/list", params);
      return c.json(response.grants ?? []);
    });
  });

  /// Universe secret inventory. Values are intentionally absent: providers
  /// expose only `hasCredential`, while grants expose token-presence flags.
  app.get("/:id/secrets", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const [providers, grants] = await Promise.all([
        client.call("credentials/providers/list", {}),
        client.call("credentials/grants/list", {}),
      ]);
      return c.json({
        providers: (providers.providers ?? [])
          .filter((provider) =>
            provider.config.type === "modelApiKey" ||
            provider.config.type === "modelOAuth" ||
            provider.config.type === "modelEndpoint"
          )
          .map(modelProviderCredentialView),
        grants: grants.grants ?? [],
      });
    });
  });

  app.post("/:id/secrets/providers", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, providerCredentialCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const params: CredentialProviderCreateParams = {
        providerId: modelProviderCredentialId(body.data.providerId),
        displayName: body.data.displayName,
        config: { type: "modelApiKey" },
        credential: body.data.credential,
      };
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/providers/create", params);
      return c.json(modelProviderCredentialView(response.provider), 201);
    });
  });

  app.delete("/:id/secrets/providers/:providerId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/providers/delete", {
        providerId: c.req.param("providerId"),
      });
      return c.json(modelProviderCredentialView(response.provider));
    });
  });

  /// Model provider API keys for Lightspeed sessions (`model:<provider>` rows).
  /// `replace` declares the row through `credentials/providers/put`, which swaps an
  /// existing one in place: the engine validates first, so a rejected
  /// replacement keeps the old key, and sessions or environment variables
  /// using the provider never see it missing.
  app.post("/:id/integrations/model-keys", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, modelKeyPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const providerId = modelProviderCredentialId(body.data.provider);
      // Without a key, an endpoint needs none, unless it is a provider that
      // authenticates with a key already: saving its settings keeps that key.
      const keyed = !body.data.credential && body.data.endpoint && body.data.replace
        && await existingModelApiKeyProvider(client, providerId);
      const config: CredentialProviderCreateParams["config"] = body.data.endpoint
        ? body.data.credential || keyed
          ? { type: "modelApiKey", endpoint: body.data.endpoint }
          : { type: "modelEndpoint", endpoint: body.data.endpoint }
        : { type: "modelApiKey" };
      const params: CredentialProviderCreateParams = {
        providerId,
        displayName: body.data.displayName,
        config,
        credential: body.data.credential,
      };
      if (body.data.replace) {
        // Creates the row when there is nothing to replace yet.
        const put = await client.call("credentials/providers/put", { ...params, providerId });
        return c.json(modelProviderCredentialView(put.provider), put.created ? 201 : 200);
      }
      const response = await client.call("credentials/providers/create", params);
      return c.json(modelProviderCredentialView(response.provider), 201);
    });
  });

  /// Whether `providerId` exists as a provider that authenticates with an API
  /// key, so a save without a key keeps it rather than declaring an endpoint
  /// that needs none.
  async function existingModelApiKeyProvider(client: ReturnType<typeof universeClient>, providerId: string): Promise<boolean> {
    try {
      const { provider } = await client.call("credentials/providers/read", { providerId });
      return provider.config.type === "modelApiKey";
    } catch (error) {
      if (error instanceof LightspeedApiError && error.kind === "notFound") return false;
      throw error;
    }
  }

  /// GitHub integration inventory: universe-owned GitHub Apps (BYO providers)
  /// and the installation grants minted through them. No secret material.
  app.get("/:id/integrations/github", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const [providers, grants] = await Promise.all([
        client.call("credentials/providers/list", {}),
        client.call("credentials/grants/list", {}),
      ]);
      return c.json({
        apps: (providers.providers ?? []).filter(
          (provider) => provider.config.type === "githubApp",
        ),
        grants: (grants.grants ?? []).filter(
          (grant) => grant.providerKind === "gitHubApp",
        ),
      });
    });
  });

  app.post("/:id/integrations/github/apps", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, gitHubAppCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const params: CredentialProviderCreateParams = {
        providerId: body.data.providerId ?? gitHubAppProviderId(body.data.appId),
        displayName: body.data.displayName,
        config: {
          type: "githubApp",
          appId: body.data.appId,
          apiBaseUrl: body.data.apiBaseUrl,
        },
        credential: body.data.privateKey,
      };
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/providers/create", params);
      return c.json(response.provider, 201);
    });
  });

  app.delete("/:id/integrations/github/apps/:providerId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/providers/delete", {
        providerId: c.req.param("providerId"),
      });
      return c.json(response.provider);
    });
  });

  /// Live from GitHub through the App's own JWT: only installations of this
  /// universe-owned App are visible, so listing is safe to expose to members.
  app.get("/:id/integrations/github/apps/:providerId/installations", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: CredentialGitHubInstallationListParams = {
        providerId: c.req.param("providerId"),
      };
      const response = await client.call("credentials/github/installations/list", params);
      return c.json(response.installations ?? []);
    });
  });

  app.post(
    "/:id/integrations/github/apps/:providerId/installations/:installationId/grant",
    async (c) => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) {
        return c.json({ error: "not found" }, 404);
      }
      const installationId = Number(c.req.param("installationId"));
      if (!Number.isSafeInteger(installationId) || installationId <= 0) {
        return c.json({ error: "installationId must be a positive integer" }, 400);
      }
      const body = await parseBody(c, gitHubInstallationGrantSchema);
      if (!body.ok) {
        return body.response;
      }
      return withApiErrors(c, async () => {
        // Retrievable, so the installation's short-lived tokens can be bound
        // into environments. That is the way a machine gets GitHub access:
        // the App's private key itself can never be bound.
        const params: CredentialGitHubInstallationGrantParams = {
          providerId: c.req.param("providerId"),
          installationId,
          exposure: "retrievable",
          displayName: body.data.displayName,
        };
        const client = universeClient(ctx.env, access.universe, access.caller);
        const response = await client.call("credentials/github/installations/grant", params);
        return c.json(response.grant, 201);
      });
    },
  );

  app.post("/:id/secrets/grants", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, tokenGrantCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const params: CredentialGrantImportParams = body.data;
      const client = universeClient(ctx.env, access.universe, access.caller);
      if (body.data.grantId) {
        try {
          const existing = await client.call("credentials/grants/read", {
            grantId: body.data.grantId,
          });
          return c.json(
            { error: credentialIdConflictMessage(body.data.grantId, existing.grant.status) },
            409,
          );
        } catch (error) {
          if (!(error instanceof LightspeedApiError && error.kind === "notFound")) {
            throw error;
          }
        }
      }
      try {
        const response = await client.call("credentials/grants/import", params);
        return c.json(response.grant, 201);
      } catch (error) {
        if (body.data.grantId && error instanceof LightspeedApiError && error.kind === "conflict") {
          return c.json(
            { error: credentialIdConflictMessage(body.data.grantId) },
            409,
          );
        }
        throw error;
      }
    });
  });

  /// Opaque, multiline-safe values for environment-variable injection. The
  /// engine's static-grant path is the encrypted write-only primitive; the
  /// dedicated provider id keeps these distinct from actual bearer tokens.
  app.post("/:id/secrets/environment", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentSecretCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      if (body.data.grantId) {
        try {
          const existing = await client.call("credentials/grants/read", {
            grantId: body.data.grantId,
          });
          return c.json(
            { error: credentialIdConflictMessage(body.data.grantId, existing.grant.status) },
            409,
          );
        } catch (error) {
          if (!(error instanceof LightspeedApiError && error.kind === "notFound")) {
            throw error;
          }
        }
      }
      try {
        const response = await client.call(
          "credentials/grants/import",
          environmentSecretGrantParams(body.data),
        );
        return c.json(response.grant, 201);
      } catch (error) {
        if (body.data.grantId && error instanceof LightspeedApiError && error.kind === "conflict") {
          return c.json(
            { error: credentialIdConflictMessage(body.data.grantId) },
            409,
          );
        }
        throw error;
      }
    });
  });

  /// Replace a token credential's value in place. The engine keeps the grant
  /// id, so every server, header, poll and environment variable that names
  /// it picks up the new value without being edited.
  app.post("/:id/secrets/grants/:grantId/replace", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, credentialReplaceSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const current = await client.call("credentials/grants/read", { grantId: c.req.param("grantId") });
      const response = await client.call("credentials/grants/put", credentialReplaceParams(current.grant, body.data));
      return c.json(response.grant);
    });
  });

  app.delete("/:id/secrets/grants/:grantId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/grants/revoke", {
        grantId: c.req.param("grantId"),
      });
      return c.json(response.grant);
    });
  });

  app.post("/:id/mcp-servers", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, mcpServerDocumentSchema);
    if (!body.ok) {
      return body.response;
    }
    const { revision, createdAtMs, updatedAtMs, ...input } = body.data;
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("mcp/servers/put", {
        server: input as unknown as McpServerInput,
      });
      return c.json(response.server, 201);
    });
  });

  /// Create-or-replace, mirroring the engine's mcp/servers/put semantics.
  /// A `revision` field from GET is forwarded as the CAS guard.
  app.put("/:id/mcp-servers/:serverId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, mcpServerDocumentSchema);
    if (!body.ok) {
      return body.response;
    }
    if (body.data.serverId !== c.req.param("serverId")) {
      return c.json({ error: "serverId in document does not match URL" }, 400);
    }
    const { revision, createdAtMs, updatedAtMs, access: _summary, ...server } = body.data;
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("mcp/servers/put", {
        server: server as unknown as McpServerInput,
        expectedRevision: revision,
      });
      return c.json(response.server);
    });
  });

  app.delete("/:id/mcp-servers/:serverId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      await client.call("mcp/servers/delete", { serverId: c.req.param("serverId") });
      return c.json({ ok: true });
    });
  });

  /// Start the engine-owned MCP OAuth flow. `mcp:<serverId>` is a virtual
  /// client id: the engine discovers protected-resource and authorization
  /// server metadata, then reuses CIMD/dynamic client registration as
  /// appropriate before creating the PKCE flow.
  app.post("/:id/mcp-servers/:serverId/oauth/start", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, mcpOAuthFlowStartSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const server = await client.call("mcp/servers/read", {
        serverId: c.req.param("serverId"),
      });
      const response = await client.call("credentials/flows/start", {
        clientId: `mcp:${c.req.param("serverId")}`,
        exposure: "brokered",
        scopes: body.data.scopes,
        audience: body.data.audience,
      });
      return c.json({
        ...response,
        serverRevision: server.server.revision,
      }, 201);
    });
  });

  app.get("/:id/mcp-servers/:serverId/oauth/flows/:flowId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("credentials/flows/read", {
        flowId: c.req.param("flowId"),
      });
      return c.json(response.flow);
    });
  });

  /// Bind the grant minted by a completed flow with the revision captured
  /// when login started. A concurrent catalog or credential edit returns a
  /// conflict instead of being overwritten after the user comes back.
  app.post("/:id/mcp-servers/:serverId/oauth/flows/:flowId/complete", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, mcpOAuthFlowCompleteSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const flowResponse = await client.call("credentials/flows/read", {
        flowId: c.req.param("flowId"),
      });
      const flow = flowResponse.flow;
      const flowError = mcpOAuthFlowCompletionError(flowResponse);
      if (flowError) {
        return c.json({ error: flowError }, 409);
      }
      const grantId = flow.grantId!;
      const serverResponse = await client.call("mcp/servers/read", {
        serverId: c.req.param("serverId"),
      });
      const current = serverResponse.server;
      if (
        current.authPolicy.type !== "optionalOAuth" &&
        current.authPolicy.type !== "requiredOAuth"
      ) {
        return c.json({ error: "MCP server does not use OAuth" }, 409);
      }
      if (current.credential?.grantId === grantId) {
        return c.json(current);
      }
      if (current.revision !== body.data.expectedRevision) {
        return c.json({
          error: "MCP server changed while OAuth authorization was in progress; retry the login against the latest server configuration",
        }, 409);
      }
      const response = await client.call("mcp/servers/put", {
        server: mcpServerInputWithOAuthGrant(current, grantId),
        expectedRevision: body.data.expectedRevision,
      });
      return c.json(response.server);
    });
  });

  /// The providers this universe may create environments from. Provider
  /// registration is deployment state and is never exposed through this
  /// member API.
  app.get("/:id/environment-providers", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/providers/list", {});
      return c.json(response.providers);
    });
  });

  app.get("/:id/environment-templates", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const providerId = c.req.query("providerId");
      if (providerId) {
        const response = await client.call("environments/templates/list", { providerId });
        return c.json(response.templates);
      }
      // One call per available provider so an unreachable provider drops
      // only its own templates instead of failing the whole listing.
      const available = await client.call("environments/providers/list", {});
      const results = await Promise.allSettled(
        available.providers.map((provider) => client.call("environments/templates/list", {
          providerId: provider.providerId,
        })),
      );
      return c.json(results.flatMap((result) =>
        result.status === "fulfilled" ? result.value.templates : []
      ));
    });
  });

  app.get("/:id/environments", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const query = environmentListQuerySchema.safeParse(c.req.query());
      if (!query.success) {
        return c.json({ error: query.error.issues[0]?.message ?? "invalid query" }, 400);
      }
      const { includeClosed, ...filters } = query.data;
      const params: EnvironmentListParams = {
        ...filters,
        ...(includeClosed === "true" ? { includeClosed: true } : {}),
      };
      const response = await client.call("environments/list", params);
      return c.json({
        environments: response.environments ?? [],
        nextAfter: response.nextAfter ?? null,
      });
    });
  });

  /// Registration keys admit outbound `lightspeed-envd` daemons as
  /// environments; each key is the group of the environments it admitted.
  app.get("/:id/environment-registration-keys", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/registration-keys/list", {});
      return c.json(response.registrationKeys ?? []);
    });
  });

  /// The plaintext secret is in the response exactly once.
  app.post("/:id/environment-registration-keys", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, registrationKeyCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const { registrationKeyId } = body.data;
      try {
        const response = await client.call(
          "environments/registration-keys/create",
          body.data as EnvironmentRegistrationKeyCreateParams,
        );
        return c.json(response, 201);
      } catch (error) {
        if (registrationKeyId && isConflict(error)) {
          const holder = await client
            .call("environments/registration-keys/read", { registrationKeyId })
            .catch(() => null);
          const revoked = holder?.registrationKey.status === "revoked";
          return c.json({ error: keyIdConflictMessage(registrationKeyId, revoked) }, 409);
        }
        throw error;
      }
    });
  });

  app.post("/:id/environment-registration-keys/:keyId/revoke", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, registrationKeyRevokeSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/registration-keys/revoke", {
        registrationKeyId: c.req.param("keyId"),
        closeEnvironments: body.data.closeEnvironments ?? false,
      });
      return c.json(response);
    });
  });

  /// Replace a key's editable policy; its identity mode never changes.
  app.put("/:id/environment-registration-keys/:keyId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, registrationKeySettingsSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: EnvironmentRegistrationKeyUpdateParams = {
        registrationKeyId: c.req.param("keyId"),
        ...body.data,
      };
      const response = await client.call("environments/registration-keys/update", params);
      return c.json(response.registrationKey);
    });
  });

  /// Retire the key's live secret and mint a new one. The plaintext secret
  /// is in the response exactly once.
  app.post("/:id/environment-registration-keys/:keyId/rotate", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/registration-keys/rotate", {
        registrationKeyId: c.req.param("keyId"),
      });
      return c.json(response);
    });
  });

  app.post("/:id/environments", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call(
        "environments/create",
        body.data as EnvironmentCreateParams,
      );
      return c.json(response.environment, 201);
    });
  });

  app.put("/:id/environments/:environmentId/ingress", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentIngressPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/ingress/put", {
        environmentId: c.req.param("environmentId"),
        enabled: body.data.enabled,
      });
      return c.json(response.environment);
    });
  });

  app.put("/:id/environments/:environmentId/power", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentPowerPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/power/put", {
        environmentId: c.req.param("environmentId"),
        power: body.data.power,
      });
      return c.json(response.environment);
    });
  });

  /// Replace an environment's display name and caller metadata.
  app.patch("/:id/environments/:environmentId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentUpdateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/update", {
        environmentId: c.req.param("environmentId"),
        ...(body.data.displayName ? { displayName: body.data.displayName } : {}),
        metadata: body.data.metadata ?? {},
      });
      return c.json(response.environment);
    });
  });

  /// Register a directly attached `lightspeed-envd` as an external environment
  /// (no provider). The request id is derived from the endpoint so repeating
  /// the registration converges on the same environment.
  app.post("/:id/environments/external", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, externalEnvironmentCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: EnvironmentExternalCreateParams = {
        requestId: externalEnvironmentRequestId(body.data.endpoint),
        endpoint: body.data.endpoint,
        displayName: body.data.displayName,
      };
      const response = await client.call("environments/external/create", params);
      return c.json(response.environment, 201);
    });
  });

  /// Declare a fixed machine as an environment under a persistent
  /// registration key. Repeating the declaration converges on the same
  /// environment, so only a first declaration answers 201.
  app.post("/:id/environments/registered", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, registeredEnvironmentPutSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const params: EnvironmentRegisteredPutParams = body.data;
      const response = await client.call("environments/registered/put", params);
      return c.json(response.environment, response.created ? 201 : 200);
    });
  });

  /// Forget the daemon bound to a declared environment so that a machine
  /// with another identity may bind to it.
  app.post("/:id/environments/:environmentId/release", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/registered/release", {
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response.environment);
    });
  });

  /// Environment-related hints for the UI (development daemon endpoint).
  app.get("/:id/environments/hints", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return c.json({ devEnvdEndpoint: ctx.env.devEnvdEndpoint });
  });

  app.get("/:id/environments/:environmentId/credentials", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/credentials/list", {
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response.credentials ?? []);
    });
  });

  app.post("/:id/environments/:environmentId/credentials", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, environmentCredentialBindSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/credentials/bind", {
        environmentId: c.req.param("environmentId"),
        envName: body.data.envName,
        source: body.data.source,
      });
      return c.json(response.credential, 201);
    });
  });

  app.delete("/:id/environments/:environmentId/credentials/:envName", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/credentials/unbind", {
        environmentId: c.req.param("environmentId"),
        envName: c.req.param("envName"),
      });
      return c.json(response.credential);
    });
  });

  app.get("/:id/environments/:environmentId/agents", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) return c.json({ error: "not found" }, 404);
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/agents/list", {
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response);
    });
  });

  app.get("/:id/environments/:environmentId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/read", {
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response.environment);
    });
  });

  app.delete("/:id/environments/:environmentId", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const response = await client.call("environments/close", {
        environmentId: c.req.param("environmentId"),
      });
      return c.json(response.environment);
    });
  });

  app.patch("/:id/workspaces/:workspaceId", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("configureResource"))
        throw new GateRefusal(403, "universe permission required: configureResource");
      const body = await parseBody(c, workspaceRenameSchema);
      if (!body.ok) return body.response;
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = (await client.call("vfs/workspaces/read", { workspaceId }));
      if (workspace.revision !== body.data.expectedRevision)
        return c.json({ error: "Workspace changed. Close this dialog and try again." }, 409);
      const response = await client.call("vfs/workspaces/update", {
        workspaceId,
        expectedRevision: body.data.expectedRevision,
        snapshotRef: workspace.headSnapshotRef,
        displayName: body.data.displayName,
      });
      return c.json(response);
    }),
  );

  app.delete("/:id/workspaces/:workspaceId", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("configureResource"))
        throw new GateRefusal(403, "universe permission required: configureResource");
      const response = await universeClient(ctx.env, access.universe, access.caller).call("vfs/workspaces/delete", {
        workspaceId: c.req.param("workspaceId"),
      });
      return c.json(response);
    }),
  );

  /// Workspace head + full manifest in one roundtrip (the explorer tree).
  app.get("/:id/workspaces/:workspaceId/tree", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspace = await client.call("vfs/workspaces/read", {
        workspaceId: c.req.param("workspaceId"),
      });
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.workspace.headSnapshotRef,
      });
      return c.json({
        workspace: workspace.workspace,
        manifest: snapshot.manifest,
        uploadLimits,
      });
    });
  });

  app.post(
    "/:id/workspaces/:workspaceId/upload",
    bodyLimit({
      maxSize: workspaceUploadBodyBytes(uploadLimits),
      onError: (c) =>
        c.json(
          {
            error: `Upload request is too large. Select up to ${formatUploadBytes(uploadLimits.maxBytes)} of files.`,
          },
          413,
        ),
    }),
    (c) =>
      withApiErrors(c, async () => {
        const access = await universeForRequest(ctx, c, c.req.param("id"));
        if (!access) return c.json({ error: "not found" }, 404);
        if (!access.actions.has("useResource"))
          throw new GateRefusal(403, "universe permission required: useResource");
        const body = await parseBody(c, uploadSchema);
        if (!body.ok) return body.response;
        const client = universeClient(ctx.env, access.universe, access.caller);
        const workspaceId = c.req.param("workspaceId");
        const { workspace } = (
          await client.call("vfs/workspaces/read", { workspaceId })
        );
        if (workspace.revision !== body.data.expectedRevision) {
          return c.json(
            { error: "Workspace changed since it was loaded — reload and retry" },
            409,
          );
        }
        const snapshot = await client.call("vfs/snapshots/read", {
          snapshotRef: workspace.headSnapshotRef,
        });
        const { manifest, files } = prepareWorkspaceUpload(
          asManifest(snapshot.manifest),
          body.data,
        );
        for (const { input, entry } of files) {
          if ("blobRef" in input) {
            // Idempotent compose validates the declared length in this universe
            // and retains the existing file until the manifest is published.
            await client.call("blobs/compose", {
              blobRef: input.blobRef, parts: [input.blobRef], sizeBytes: input.sizeBytes,
            });
            continue;
          }
          const stored = (
            await client.call("blobs/put", {
              blobs: [{ bytesBase64: input.contentBase64 }],
            })
          ).blobs?.[0];
          if (!stored) throw new Error("Blob upload returned nothing");
          entry.blob_ref = stored.blobRef;
        }
        return c.json(
          await commitHead(
            client,
            workspaceId,
            manifest,
            body.data.expectedRevision,
          ),
        );
      }),
  );

  app.post("/:id/workspaces/:workspaceId/rename", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("useResource"))
        throw new GateRefusal(403, "universe permission required: useResource");
      const body = await parseBody(c, workspaceEntryRenameSchema);
      if (!body.ok) return body.response;
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = (
        await client.call("vfs/workspaces/read", { workspaceId })
      );
      if (workspace.revision !== body.data.expectedRevision)
        return c.json(
          { error: "Workspace changed. Close this dialog and try again." },
          409,
        );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.headSnapshotRef,
      });
      const manifest = renameWorkspaceEntry(
        asManifest(snapshot.manifest), body.data.path, body.data.name,
      );
      return c.json(
        await commitHead(client, workspaceId, manifest, body.data.expectedRevision),
      );
    }),
  );

  app.post("/:id/workspaces/:workspaceId/move", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("useResource"))
        throw new GateRefusal(403, "universe permission required: useResource");
      const body = await parseBody(c, workspaceEntryMoveSchema);
      if (!body.ok) return body.response;
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = (
        await client.call("vfs/workspaces/read", { workspaceId })
      );
      if (workspace.revision !== body.data.expectedRevision)
        return c.json(
          { error: "Workspace changed. Reload and try the move again." },
          409,
        );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.headSnapshotRef,
      });
      const manifest = moveWorkspaceEntry(
        asManifest(snapshot.manifest), body.data.path, body.data.destination,
      );
      return c.json(
        await commitHead(client, workspaceId, manifest, body.data.expectedRevision),
      );
    }),
  );

  // Several entries at once: every edit lands in one manifest, committed
  // once, so the workspace gets one new revision or none.
  app.post("/:id/workspaces/:workspaceId/entries/delete", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("useResource"))
        throw new GateRefusal(403, "universe permission required: useResource");
      const body = await parseBody(c, workspaceEntriesDeleteSchema);
      if (!body.ok) return body.response;
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = await client.call("vfs/workspaces/read", { workspaceId });
      if (workspace.revision !== body.data.expectedRevision)
        return c.json(
          { error: "Workspace changed. Review the selection and try again." },
          409,
        );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.headSnapshotRef,
      });
      const manifest = removeWorkspaceEntries(asManifest(snapshot.manifest), body.data.paths);
      return c.json(
        await commitHead(client, workspaceId, manifest, body.data.expectedRevision),
      );
    }),
  );

  app.post("/:id/workspaces/:workspaceId/entries/move", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("useResource"))
        throw new GateRefusal(403, "universe permission required: useResource");
      const body = await parseBody(c, workspaceEntriesMoveSchema);
      if (!body.ok) return body.response;
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = await client.call("vfs/workspaces/read", { workspaceId });
      if (workspace.revision !== body.data.expectedRevision)
        return c.json(
          { error: "Workspace changed. Reload and try the move again." },
          409,
        );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.headSnapshotRef,
      });
      const manifest = moveWorkspaceEntries(
        asManifest(snapshot.manifest), body.data.paths, body.data.parent,
      );
      return c.json(
        await commitHead(client, workspaceId, manifest, body.data.expectedRevision),
      );
    }),
  );

  app.delete("/:id/workspaces/:workspaceId/entries", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      if (!access.actions.has("useResource"))
        throw new GateRefusal(403, "universe permission required: useResource");
      const parsed = workspaceEntryDeleteSchema.safeParse({
        path: c.req.query("path"),
        expectedRevision: c.req.query("expectedRevision")
          ? Number(c.req.query("expectedRevision"))
          : undefined,
      });
      if (!parsed.success)
        return c.json(
          { error: "A valid path and expectedRevision are required" },
          400,
        );
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const { workspace } = (
        await client.call("vfs/workspaces/read", { workspaceId })
      );
      if (workspace.revision !== parsed.data.expectedRevision)
        return c.json(
          {
            error: "Workspace changed. Review the folder or file and try again.",
          },
          409,
        );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.headSnapshotRef,
      });
      const manifest = removeWorkspaceEntry(
        asManifest(snapshot.manifest),
        parsed.data.path,
      );
      return c.json(
        await commitHead(
          client,
          workspaceId,
          manifest,
          parsed.data.expectedRevision,
        ),
      );
    }),
  );

  app.get("/:id/workspaces/:workspaceId/download", (c) =>
    withApiErrors(c, async () => {
      const access = await universeForRequest(ctx, c, c.req.param("id"));
      if (!access) return c.json({ error: "not found" }, 404);
      const client = universeClient(ctx.env, access.universe, access.caller);
      const { workspace } = (
        await client.call("vfs/workspaces/read", {
          workspaceId: c.req.param("workspaceId"),
        })
      );
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: c.req.query("snapshotRef") ?? workspace.headSnapshotRef,
      });
      return workspaceDownload(
        asManifest(snapshot.manifest),
        c.req.query("path") ?? "",
        workspace.workspaceId,
        (blobRef, range) => client.openDownload("blobs/read", { blobRef }, {
          signal: c.req.raw.signal, headers: range ? { range } : {}, acceptUnsatisfiableRange: true,
        }),
        c.req.header("range"), c.req.raw.signal, c.req.method === "HEAD",
      );
    }),
  );

  /// Write a file: upload the blob, graft it into the head manifest,
  /// commit the new snapshot, advance the head at `expectedRevision`.
  /// The engine validates the manifest and enforces the revision (409).
  app.put("/:id/workspaces/:workspaceId/files/:path{.+}", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, filePutSchema);
    if (!body.ok) {
      return body.response;
    }
    const bytesBase64 =
      body.data.contentBase64 ??
      Buffer.from(body.data.contentText ?? "", "utf8").toString("base64");
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const manifest = await headManifestAt(
        client,
        c.req.param("workspaceId"),
        body.data.expectedRevision,
      );
      if (manifest instanceof Response) {
        return manifest;
      }
      const put = await client.call("blobs/put", { blobs: [{ bytesBase64 }] });
      const stored = put.blobs?.[0];
      if (!stored) {
        return c.json({ error: "engine error: blob upload returned nothing" }, 502);
      }
      try {
        setFile(manifest, c.req.param("path"), {
          kind: "file",
          blob_ref: stored.blobRef,
          size_bytes: stored.bytes,
          ...(body.data.mediaType ? { media_type: body.data.mediaType } : {}),
          executable: false,
        });
      } catch (error) {
        if (error instanceof VfsPathError) {
          return c.json({ error: error.message }, 400);
        }
        throw error;
      }
      return c.json(
        await commitHead(client, c.req.param("workspaceId"), manifest, body.data.expectedRevision),
      );
    });

    async function headManifestAt(
      client: LightspeedClient,
      workspaceId: string,
      expectedRevision: number,
    ): Promise<VfsManifest | Response> {
      const workspace = await client.call("vfs/workspaces/read", { workspaceId });
      if (workspace.workspace.revision !== expectedRevision) {
        return c.json(
          { error: "workspace changed since it was loaded — reload and retry" },
          409,
        );
      }
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.workspace.headSnapshotRef,
      });
      return asManifest(snapshot.manifest);
    }
  });

  app.delete("/:id/workspaces/:workspaceId/files/:path{.+}", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const expectedRevision = Number(c.req.query("expectedRevision"));
    if (!Number.isInteger(expectedRevision) || expectedRevision < 0) {
      return c.json({ error: "expectedRevision query parameter is required" }, 400);
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      const workspaceId = c.req.param("workspaceId");
      const workspace = await client.call("vfs/workspaces/read", { workspaceId });
      if (workspace.workspace.revision !== expectedRevision) {
        return c.json(
          { error: "workspace changed since it was loaded — reload and retry" },
          409,
        );
      }
      const snapshot = await client.call("vfs/snapshots/read", {
        snapshotRef: workspace.workspace.headSnapshotRef,
      });
      const manifest = asManifest(snapshot.manifest);
      if (!removeFile(manifest, c.req.param("path"))) {
        return c.json({ error: "file not found" }, 404);
      }
      return c.json(await commitHead(client, workspaceId, manifest, expectedRevision));
    });
  });

  app.post("/:id/workspaces", async (c) => {
    const access = await universeForRequest(ctx, c, c.req.param("id"));
    if (!access) {
      return c.json({ error: "not found" }, 404);
    }
    const body = await parseBody(c, workspaceCreateSchema);
    if (!body.ok) {
      return body.response;
    }
    return withApiErrors(c, async () => {
      const client = universeClient(ctx.env, access.universe, access.caller);
      // No snapshotRef: the engine starts the workspace from the empty
      // snapshot. Friendly id derived from the display name (profile
      // workspace links reference workspaceId — "notes" beats an opaque mint);
      // nothing given → the engine mints one.
      const workspaceId =
        body.data.workspaceId ??
        (body.data.displayName ? slugify(body.data.displayName) : null);
      const response = await client.call("vfs/workspaces/create", {
        workspaceId,
        displayName: body.data.displayName ?? null,
      });
      return c.json(response.workspace, 201);
    });
  });

  return app;
}

/// Default provider id for a universe-owned GitHub App: stable per App so a
/// re-registration of the same App conflicts instead of duplicating.
export function gitHubAppProviderId(appId: string): string {
  return `github-app:${appId.trim()}`;
}

export function modelProviderCredentialId(providerId: string): string {
  return providerId.startsWith("model:") ? providerId : `model:${providerId}`;
}

export function mcpOAuthFlowCompletionError(
  response: CredentialFlowStatusResponse,
): string | null {
  switch (response.flow.status) {
    case "completed":
      return response.flow.grantId ? null : "completed OAuth flow returned no access grant";
    case "pending":
      return "OAuth authorization is still pending";
    case "failed":
      return response.flow.error
        ? `OAuth authorization failed: ${response.flow.error}`
        : "OAuth authorization failed";
    case "expired":
      return "OAuth authorization expired; start a new login";
  }
}

export function mcpServerInputWithOAuthGrant(
  server: McpServerView,
  grantId: string,
): McpServerInput {
  return {
    serverId: server.serverId,
    displayName: server.displayName,
    serverUrl: server.serverUrl,
    defaultServerLabel: server.defaultServerLabel,
    description: server.description,
    allowedTools: server.allowedTools,
    execution: server.execution,
    exposure: server.exposure,
    approval: server.approval,
    deferLoading: server.deferLoading,
    allowPrivateNetwork: server.allowPrivateNetwork,
    authPolicy: server.authPolicy,
    credential: { type: "authGrant", grantId },
    status: server.status === "needsAuthConfig" ? "active" : server.status,
  };
}

export function credentialIdConflictMessage(grantId: string, status?: string): string {
  if (status === "revoked") {
    return `credential ID "${grantId}" belongs to a revoked access credential and cannot be reused; leave it blank to generate a new ID or choose another`;
  }
  const state = status ? `an access credential with status "${status}"` : "another access credential";
  return `credential ID "${grantId}" already belongs to ${state}; leave it blank to generate a new ID or choose another`;
}

function isConflict(error: unknown): boolean {
  return error instanceof LightspeedApiError && error.kind === "conflict";
}

/// The engine deliberately namespaces model credentials as
/// `model:<ModelSelection.providerId>`. Keep that storage detail out of the UI
/// while retaining the full row id for unambiguous removal and legacy cleanup.
export function modelProviderCredentialView<
  T extends { providerId: string; config: { type: string } },
>(provider: T) {
  const credentialId = provider.providerId;
  const providerId = credentialId.startsWith("model:")
    ? credentialId.slice("model:".length)
    : credentialId;
  return {
    ...provider,
    providerId,
    credentialId,
    usableForModels: credentialId === modelProviderCredentialId(providerId),
  };
}

/// Commit the edited manifest and advance the workspace head at the
/// loaded revision. Engine-side revision check is the real guard — the
/// earlier read-time check only gives a friendlier error.
async function commitHead(
  client: LightspeedClient,
  workspaceId: string,
  manifest: VfsManifest,
  expectedRevision: number,
) {
  const commit = await client.call("vfs/snapshots/commit", { manifest });
  const updated = await client.call("vfs/workspaces/update", {
    workspaceId,
    snapshotRef: commit.snapshotRef,
    expectedRevision,
  });
  return { workspace: updated.workspace };
}
