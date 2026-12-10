/// Universe secrets and what is built on them: credentials, model provider
/// keys, GitHub Apps, model discovery, and setup installation. Secret values
/// are accepted and dropped; only the non-secret views the real gateway
/// returns are kept.
import { Hono } from "hono";
import { demoOrganizationActions, demoUniverseActions } from "../access";
import { modelDefaultsPutSchema } from "@lightspeed-ai/platform-shared";
import type {
  ModelEndpointConfig,
  ModelListResponse,
  ModelProviderDiscovery,
  SecretCredential,
  SecretProvider,
} from "@/api";
import { mcpServer } from "../fixtures/builders";
import { DEMO_API_KIND_EFFORTS, type DemoStore, type UniverseState } from "../store";
import { managedBy, managedRefusal } from "../template-lock";
import { badRequest, conflict, notFound, parseRequestHeaders, readBody, universeFor } from "./common";
import { sharedInventory } from "./vaults";

const MODEL_PROVIDER_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
const ENDPOINT_API_KINDS = new Set<string>(["openai:responses", "openai:completions"]);
const ENVIRONMENT_SECRET_PROVIDER_ID = "environment-secret";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function optionalString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

function hex(): string {
  return crypto.randomUUID().replace(/-/g, "");
}

/// The engine namespaces model credentials as `model:<providerId>`.
function providerRowIdFor(providerId: string): string {
  return providerId.startsWith("model:") ? providerId : `model:${providerId}`;
}

function findModelProvider(universe: UniverseState, providerRowId: string): SecretProvider | undefined {
  return universe.secrets.providers.find((provider) => provider.providerRowId === providerRowId);
}

function findCredential(universe: UniverseState, credentialId: string): SecretCredential | undefined {
  return universe.secrets.credentials.find((credential) => credential.credentialId === credentialId);
}

function credentialIdConflictMessage(credentialId: string, status?: string): string {
  if (status === "revoked") {
    return `credential ID "${credentialId}" belongs to a revoked access credential and cannot be reused; leave it blank to generate a new ID or choose another`;
  }
  const state = status ? `an access credential with status "${status}"` : "another access credential";
  return `credential ID "${credentialId}" already belongs to ${state}; leave it blank to generate a new ID or choose another`;
}

interface CredentialInit {
  providerId: string;
  providerKind: SecretCredential["providerKind"];
  credentialId?: string;
  displayName?: string | null;
  subjectHint?: string | null;
  exposure?: SecretCredential["exposure"];
  createdBy?: SecretCredential["createdBy"];
  scopes?: string[];
  audience?: string | null;
  expiresAtMs?: number | null;
  hasRefreshToken?: boolean;
  metadata?: Record<string, unknown>;
}

/// `credentials/create`: the secret is dropped on the floor, the metadata
/// row is what every read returns.
function mintCredential(store: DemoStore, universe: UniverseState, init: CredentialInit): SecretCredential {
  const now = Date.now();
  const credential: SecretCredential = {
    credentialId: init.credentialId ?? store.nextId("cred"),
    providerId: init.providerId,
    providerKind: init.providerKind,
    displayName: init.displayName ?? null,
    subjectHint: init.subjectHint ?? null,
    status: "active",
    exposure: init.exposure ?? "brokered",
    createdBy: init.createdBy ?? { kind: "actor", id: store.currentUser.id },
    scopes: init.scopes ?? [],
    audience: init.audience ?? null,
    hasSecret: true,
    hasRefreshToken: init.hasRefreshToken ?? false,
    expiresAtMs: init.expiresAtMs ?? null,
    lastLeasedAtMs: null,
    leaseCount: 0,
    metadata: init.metadata ?? {},
    createdAtMs: now,
    updatedAtMs: now,
  };
  universe.secrets.credentials.push(credential);
  return credential;
}

function revokeCredential(credential: SecretCredential): SecretCredential {
  if (credential.status !== "revoked") {
    credential.status = "revoked";
    credential.updatedAtMs = Date.now();
  }
  return credential;
}

function parseEndpoint(value: unknown): ModelEndpointConfig | { error: string } | null {
  if (value === undefined || value === null) return null;
  if (!isRecord(value)) return { error: "endpoint must be an object" };
  const baseUrl = optionalString(value.baseUrl);
  try {
    new URL(baseUrl ?? "");
  } catch {
    return { error: "endpoint baseUrl must be a valid URL" };
  }
  const apiKinds = Array.isArray(value.apiKinds)
    ? value.apiKinds.filter((kind): kind is ModelEndpointConfig["apiKinds"][number] =>
      typeof kind === "string" && ENDPOINT_API_KINDS.has(kind))
    : [];
  if (apiKinds.length === 0) return { error: "endpoint needs at least one API kind" };
  if (new Set(apiKinds).size !== apiKinds.length) return { error: "API kinds must be unique" };
  const parsedHeaders = parseRequestHeaders(value.headers, "model endpoint");
  if ("error" in parsedHeaders) return parsedHeaders;
  const headers = parsedHeaders.headers;
  return { baseUrl: baseUrl ?? "", apiKinds, ...(Object.keys(headers).length > 0 ? { headers } : {}) };
}

function endpointApiKinds(provider: SecretProvider): string[] {
  const endpoint = provider.config.type === "githubApp" ? null : provider.config.endpoint;
  return endpoint?.apiKinds ?? ["openai:responses"];
}

/// Credential state as `models/list` would report it for a universe with no
/// shared vaults: its own row decides, and a provider it has no row for,
/// built-in or not, is missing.
function credentialStatus(
  universe: UniverseState,
  provider: Pick<ModelProviderDiscovery, "providerId">,
): Pick<ModelProviderDiscovery, "credential" | "credentialSource" | "error"> {
  const secret = findModelProvider(universe, providerRowIdFor(provider.providerId));
  if (secret && (secret.status !== "active" || !secret.usableForModels)) {
    return { credential: "invalid", credentialSource: "universe", error: "Provider is disabled or unusable." };
  }
  if (secret?.status === "active" && secret.hasSecret) {
    return { credential: "configured", credentialSource: "universe", error: null };
  }
  // Declared without its key: the universe row wins over any shared vault.
  if (secret?.status === "active" && secret.config.type === "modelApiKey") {
    return { credential: "missing", credentialSource: "universe", error: null };
  }
  if (secret?.status === "active" && secret.config.type === "modelEndpoint") {
    return { credential: "notRequired", credentialSource: "universe", error: null };
  }
  return { credential: "missing", credentialSource: "none", error: null };
}

function modelDiscovery(universe: UniverseState): ModelListResponse {
  const known = new Set<string>();
  const providers: ModelProviderDiscovery[] = (universe.models.providers ?? []).map((provider) => {
    known.add(provider.providerId);
    return { ...provider, ...credentialStatus(universe, provider) };
  });
  // Providers added on Models that the fixture never listed
  // show up configured, with nothing discovered from them yet.
  for (const secret of universe.secrets.providers) {
    if (known.has(secret.providerId) || !secret.usableForModels || secret.status !== "active") continue;
    known.add(secret.providerId);
    providers.push({
      providerId: secret.providerId,
      apiKinds: endpointApiKinds(secret),
      fetchedAtMs: Date.now(),
      ...credentialStatus(universe, { providerId: secret.providerId }),
    });
  }
  // Models discovered through a provider that lost its credential go with
  // it; models of providers the fixture never described stay listed.
  const unusable = new Set(
    providers
      .filter((provider) => provider.credential !== "configured" && provider.credential !== "notRequired")
      .map((provider) => provider.providerId),
  );
  return {
    models: (universe.models.models ?? []).filter((model) => !unusable.has(model.providerId)),
    providers,
    apiKinds: universe.models.apiKinds ?? DEMO_API_KIND_EFFORTS,
  };
}

export function secretRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.get("/:id/secrets", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    return c.json({ ...universe.secrets, shared: sharedInventory(store, universe) });
  });

  app.post("/:id/secrets/providers", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{ providerId?: unknown; displayName?: unknown; secret?: unknown }>(c);
    const providerId = body.providerId;
    if (providerId !== "openai" && providerId !== "anthropic") {
      return badRequest(c, "providerId must be openai or anthropic");
    }
    if (typeof body.secret !== "string" || !body.secret) {
      return badRequest(c, "secret is required");
    }
    const providerRowId = providerRowIdFor(providerId);
    if (findModelProvider(universe, providerRowId)) {
      return conflict(c, `model provider ${providerId} already has a credential`);
    }
    const now = Date.now();
    const provider: SecretProvider = {
      providerId,
      providerRowId,
      usableForModels: true,
      providerKind: "modelApiKey",
      displayName: optionalString(body.displayName) ?? null,
      config: { type: "modelApiKey" },
      hasSecret: true,
      status: "active",
      createdAtMs: now,
      updatedAtMs: now,
    };
    universe.secrets.providers.push(provider);
    return c.json(provider, 201);
  });

  app.delete("/:id/secrets/providers/:providerId", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const index = universe.secrets.providers.findIndex(
      (provider) => provider.providerRowId === c.req.param("providerId"),
    );
    if (index < 0) return notFound(c);
    const [provider] = universe.secrets.providers.splice(index, 1);
    return c.json(provider);
  });

  app.post("/:id/secrets/credentials", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{
      credentialId?: unknown;
      displayName?: unknown;
      subjectHint?: unknown;
      exposure?: unknown;
      secret?: unknown;
    }>(c);
    if (typeof body.secret !== "string" || !body.secret) return badRequest(c, "secret is required");
    const credentialId = optionalString(body.credentialId);
    const existing = credentialId ? findCredential(universe, credentialId) : undefined;
    if (credentialId && existing) return conflict(c, credentialIdConflictMessage(credentialId, existing.status));
    const credential = mintCredential(store, universe, {
      credentialId,
      providerId: "static",
      providerKind: "staticToken",
      displayName: optionalString(body.displayName),
      subjectHint: optionalString(body.subjectHint),
      exposure: body.exposure === "retrievable" ? "retrievable" : "brokered",
    });
    return c.json(credential, 201);
  });

  /// Opaque, multiline-safe values for environment-variable injection; the
  /// dedicated provider id keeps them distinct from bearer tokens.
  app.post("/:id/secrets/environment", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{ credentialId?: unknown; displayName?: unknown; secret?: unknown }>(c);
    if (typeof body.secret !== "string" || !body.secret) return badRequest(c, "secret is required");
    if (body.secret.includes("\0")) return badRequest(c, "environment secrets cannot contain NUL bytes");
    const credentialId = optionalString(body.credentialId);
    const existing = credentialId ? findCredential(universe, credentialId) : undefined;
    if (credentialId && existing) return conflict(c, credentialIdConflictMessage(credentialId, existing.status));
    const credential = mintCredential(store, universe, {
      credentialId,
      providerId: ENVIRONMENT_SECRET_PROVIDER_ID,
      providerKind: "staticToken",
      exposure: "retrievable",
      displayName: optionalString(body.displayName),
    });
    return c.json(credential, 201);
  });

  app.delete("/:id/secrets/credentials/:credentialId", (c) => {
    const universe = universeFor(store, c);
    const credential = universe ? findCredential(universe, c.req.param("credentialId")) : undefined;
    if (!universe || !credential) return notFound(c);
    // A managed credential keeps its place; setting its value stays open.
    const owner = managedBy(store, universe, "credential", credential.credentialId);
    if (owner) return managedRefusal(c, owner, "credential", credential.credentialId);
    return c.json(revokeCredential(credential));
  });

  /// A new secret for an active token or environment secret, kept under the
  /// same id like the engine's in-place replacement; a credential declared
  /// without a secret gets its first one. The demo stores no secrets, so only
  /// the credential's secret flag and timestamps move.
  app.post("/:id/secrets/credentials/:credentialId/replace", async (c) => {
    const universe = universeFor(store, c);
    const credential = universe ? findCredential(universe, c.req.param("credentialId")) : undefined;
    if (!credential) return notFound(c);
    const body = await readBody(c);
    if (typeof body.secret !== "string" || !body.secret) {
      return badRequest(c, "a new secret is required");
    }
    if (credential.providerKind !== "staticToken" || credential.status !== "active") {
      return badRequest(c, "only active token credentials can have their secret replaced");
    }
    credential.hasSecret = true;
    credential.updatedAtMs = Date.now();
    return c.json(credential);
  });

  /// Active credentials for credential selection: the universe's own, then those
  /// of its shared vaults unless only its own are asked for.
  app.get("/:id/credentials", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const credentials = c.req.query("scope") === "own"
      ? universe.secrets.credentials
      : [...universe.secrets.credentials, ...sharedInventory(store, universe).credentials];
    return c.json(credentials.filter((credential) => credential.status === "active"));
  });

  app.get("/:id/integrations/github", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    return c.json({
      apps: universe.githubApps,
      credentials: universe.secrets.credentials.filter((credential) => credential.providerKind === "gitHubApp"),
    });
  });

  /// Model provider keys and OpenAI-compatible endpoints (`model:<provider>`
  /// rows). `replace` swaps the row in place.
  app.post("/:id/integrations/model-keys", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{
      provider?: unknown;
      secret?: unknown;
      endpoint?: unknown;
      displayName?: unknown;
      replace?: unknown;
    }>(c);
    const providerId = optionalString(body.provider) ?? "";
    if (!MODEL_PROVIDER_ID.test(providerId)) return badRequest(c, "provider id is invalid");
    const secret = typeof body.secret === "string" && body.secret ? body.secret : null;
    const endpoint = parseEndpoint(body.endpoint);
    if (endpoint && "error" in endpoint) return badRequest(c, endpoint.error);
    const builtIn = providerId === "openai" || providerId === "anthropic";
    if (!builtIn && !endpoint) return badRequest(c, "custom model providers require an endpoint");
    if (providerId === "anthropic" && endpoint) {
      return badRequest(c, "Anthropic-compatible endpoint overrides are not supported");
    }
    if (!secret && !endpoint) return badRequest(c, "a model provider requires an API key or endpoint");
    const providerRowId = providerRowIdFor(providerId);
    const existing = findModelProvider(universe, providerRowId);
    if (existing && body.replace !== true) {
      return conflict(c, `model provider ${providerId} already has a credential; replace it instead`);
    }
    const config: SecretProvider["config"] = endpoint
      ? secret
        ? { type: "modelApiKey", endpoint }
        : { type: "modelEndpoint", endpoint }
      : { type: "modelApiKey" };
    const now = Date.now();
    const provider: SecretProvider = {
      providerId,
      providerRowId,
      usableForModels: true,
      providerKind: config.type === "modelEndpoint" ? "modelEndpoint" : "modelApiKey",
      displayName: optionalString(body.displayName) ?? null,
      config,
      hasSecret: secret !== null,
      status: "active",
      createdAtMs: existing?.createdAtMs ?? now,
      updatedAtMs: now,
    };
    if (existing) {
      universe.secrets.providers.splice(universe.secrets.providers.indexOf(existing), 1, provider);
    } else {
      universe.secrets.providers.push(provider);
    }
    return c.json(provider, 201);
  });

  app.get("/:id/models", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    return c.json(modelDiscovery(universe));
  });

  app.get("/:id/models/defaults", (c) => {
    const universe = universeFor(store, c);
    return universe ? c.json(universe.modelDefaults) : notFound(c);
  });

  app.put("/:id/models/defaults", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    if (!demoUniverseActions(store, universe).has("configureResource")) return c.json({ error: "universe permission required: configureResource" }, 403);
    const body = modelDefaultsPutSchema.safeParse(await readBody(c));
    if (!body.success) return badRequest(c, body.error.issues[0]?.message ?? "Invalid defaults update");
    const owner = managedBy(store, universe, "modelDefault", body.data.slot);
    if (owner) return managedRefusal(c, owner, "modelDefault", body.data.slot);
    if (body.data.expectedRevision !== universe.modelDefaults.revision) return conflict(c, "Model defaults changed elsewhere.");
    universe.modelDefaults = { ...universe.modelDefaults, [body.data.slot]: body.data.model, revision: universe.modelDefaults.revision + 1 };
    return c.json(universe.modelDefaults);
  });

  return app;
}
