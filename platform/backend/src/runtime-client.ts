import { isDeepStrictEqual } from "node:util";
import {
  LightspeedClient,
  LightspeedApiError,
  type CallOptions,
  type DownloadOptions,
  type ClientOperationId,
  type ClientOperationParams,
  type ClientOperationResult,
  type OperationParams,
  type OperationResult,
  type SessionFollowParams,
  type SessionView,
  type UniverseWatchParams,
  type WatchKind,
} from "@lightspeed-ai/sdk";
import {
  FEATURES,
  canChooseSessionModel,
  canCloseSession,
  canRenameSession,
  canDeleteSession,
  effectiveFeatures,
  featureOfMethod,
  firstSendSessionId,
  type FeatureKey,
  type FeatureStates,
  type UniverseAction,
} from "@lightspeed-ai/platform-shared";
import type { AppContext } from "./context.js";
import type { ServerEnv } from "./env.js";
import { METHOD_ACTIONS, SESSION_TARGET_OPERATIONS, VAULT_METHOD_ACTIONS } from "./routes/method-actions.js";
import {
  credentialValueOnly, editAttachmentsOf, lockMessage, lockTarget, managedAttachmentMessage, signInOnly, templateLock, workspaceOwnedMessage,
  type LockTarget, type TemplateLock, type TemplateOwner,
} from "./template-lock.js";

export class RuntimeUnconfigured extends Error {
  constructor() { super("runtime endpoint and Platform runtime token required"); }
}

/// A refusal the Platform makes itself, before the request reaches core.
export class GateRefusal extends Error {
  constructor(readonly status: 400 | 403 | 404 | 409, message: string) { super(message); }
}

/// A write refused because a template manages what it changes: a conflict
/// that names the template, so that a client can point to where the change
/// belongs.
export class TemplateLockRefusal extends GateRefusal {
  readonly templateId: string;
  /// The template's handle, or "the universe document" for the universe's own document.
  readonly templateHandle: string;
  readonly owner: TemplateOwner["owner"];
  constructor(message: string, owner: Pick<TemplateOwner, "templateId" | "handle" | "owner">) {
    super(409, message);
    this.templateId = owner.templateId;
    this.templateHandle = owner.handle;
    this.owner = owner.owner;
  }
}

/// The admitted human or service user actor and the universe actions it
/// holds: the union of every role it has there, including Owner through
/// organization or deployment administration.
export interface UniverseCaller {
  actorId: string;
  actions: ReadonlySet<UniverseAction>;
  /// Whether the deployment lets this caller mint registration key secrets.
  /// A deployment can reserve it to Organization Admins; the method's
  /// universe action applies as well.
  mintsRegistrationKeys: boolean;
}

/// Methods only a session's creator or a universe Owner may call: sharing
/// a session and making it unshared again. A caller who reaches unshared
/// work (an Owner) skips this check.
const CREATOR_OPERATIONS: ReadonlySet<string> = new Set(["session/share", "session/unshare"]);
/// Methods that may name a session that does not exist yet.
const CREATION_OPERATIONS: ReadonlySet<string> = new Set(["session/start"]);
/// Registration key methods that return a new secret.
const REGISTRATION_KEY_MINTING: ReadonlySet<string> = new Set([
  "environments/registration-keys/create",
  "environments/registration-keys/rotate",
  "environments/registration-keys/put",
]);

/// Deployment methods, with the Platform's runtime token and no universe or
/// actor. Callers must authorize the deployment operation first. `universe`
/// selects the universe a universe method addresses.
export function deploymentClient(env: ServerEnv, universe?: string): LightspeedClient {
  return new LightspeedClient({ ...clientOptions(env, {}), ...(universe === undefined ? {} : { universe }) });
}

/// The universe action a vault method requires on a universe's own vault,
/// whose id is the universe's: reading its contents is reading the universe,
/// and changing them is configuring its resources.
const OWN_VAULT_ACTIONS: Readonly<Record<"read" | "configure", UniverseAction>> = {
  read: "read",
  configure: "configureResource",
};

/// The universe action `method` requires of a member: a universe method's
/// own, or for a vault method the action it maps to on the universe's own
/// vault. Undefined for a method no member calls.
function memberMethodAction(method: string): UniverseAction | undefined {
  const vault = VAULT_METHOD_ACTIONS[method];
  return vault ? OWN_VAULT_ACTIONS[vault] : METHOD_ACTIONS[method];
}

/// Whether `vault` names the universe's own vault: the universe's id, never
/// its handle, which a shared vault's handle could equal.
export function isOwnVault(vault: unknown, universeId: string): boolean {
  return typeof vault === "string" && vault.toLowerCase() === universeId.toLowerCase();
}

/// The refusal for a feature that is off in the universe, or null while it
/// is on. `features` is what the universe stored. The universe gate applies
/// this to every call; a route asks directly when it does work of its own
/// (an outbound request, a stored credential) before its first gated call.
export function featureRefusal(features: unknown, feature: FeatureKey): GateRefusal | null {
  return featureOff(effectiveFeatures(features), feature);
}

function featureOff(features: FeatureStates, feature: FeatureKey): GateRefusal | null {
  return features[feature] ? null : new GateRefusal(403, `${FEATURES[feature].label} are turned off in this universe`);
}

/// Universe operations on a principal's behalf: the runtime token selects the
/// universe and asserts its actor identity; every call passes the role gate
/// and the template lock. `universe` is the Platform's universe record: the
/// lock reads the ownership record by its `id`. `features` contains stored
/// overrides; omitted features use their defaults.
export function universeClient(
  ctx: Pick<AppContext, "env" | "db">,
  universe: { id: string; lightspeedUniverseId: string; features?: unknown },
  caller: UniverseCaller,
): UniverseClient {
  return new UniverseClient(
    { ...clientOptions(ctx.env, {"x-lightspeed-actor": caller.actorId}), universe: universe.lightspeedUniverseId },
    universe.lightspeedUniverseId,
    caller,
    effectiveFeatures(universe.features),
    templateLock(ctx.db, universe.id),
    ctx.env.allowAnonymousApplications !== false,
  );
}

/// Methods whose body the template lock reads: the id is in the body, what
/// the write changes is compared with the live resource, or it may attach a
/// managed workspace with `edit`.
const TEMPLATE_LOCK_BODIES: ReadonlySet<string> = new Set([
  "mcp/servers/put",
  "profiles/put",
  "profiles/create",
  "credentials/create",
  "credentials/put",
  "vfs/workspaces/update",
  "session/start",
  "session/config/put",
]);

export function clientOptions(env: ServerEnv, headers: Record<string, string>) {
  if (!env.lightspeedApiUrl || !env.lightspeedApiToken) throw new RuntimeUnconfigured();
  // The token only ever goes to the configured runtime.
  const resolved = new URL(env.lightspeedApiUrl);
  if (resolved.username || resolved.password) throw new RuntimeUnconfigured();
  return {
    endpoint: resolved.href,
    fetch: (input: Parameters<typeof fetch>[0], init?: RequestInit) => globalThis.fetch(input, { ...init, redirect: "error" }),
    headers: { authorization: `Bearer ${env.lightspeedApiToken}`, ...headers },
  };
}

/// Admission checks feature switches, the method's universe action, and
/// session visibility. A caller holding `accessPrivateSessions` reaches every
/// session; others see their own or shared sessions, with creator-only
/// operations restricted to the creator. Vault methods reach only the
/// universe's own vault, under the universe action their vault action maps
/// to; a shared vault is reached with deployment authority, never through a
/// universe's gate. A write to what a template manages is refused (see
/// `TemplateLock`); the lock is part of construction, so no caller can leave
/// it out.
export class UniverseClient extends LightspeedClient {
  constructor(
    options: ConstructorParameters<typeof LightspeedClient>[0],
    private readonly universeId: string,
    private readonly caller: UniverseCaller,
    private readonly features: FeatureStates,
    private readonly lock: TemplateLock,
    private readonly allowAnonymousApplications: boolean,
  ) {
    super(options);
  }

  authorizeWatch(params: UniverseWatchParams = {}): UniverseWatchParams {
    if (!this.can("read")) throw new GateRefusal(403, "universe permission required: read");
    const requested = params.kinds ?? ["session", "bot", "environment", "workspace"];
    const kinds: WatchKind[] = requested.filter(kind => kind !== "bot" || this.features.bots);
    if (!kinds.length) throw new GateRefusal(403, "no enabled collections requested");
    return {
      kinds,
      ...(this.can("accessPrivateSessions") ? (params.visibleTo ? { visibleTo: params.visibleTo } : {}) : { visibleTo: this.caller.actorId }),
    };
  }

  override async openWatch(params: UniverseWatchParams = {}, options: CallOptions = {}): Promise<Response> {
    return super.openWatch(this.authorizeWatch(params), options);
  }

  override async openFollowSession(params: SessionFollowParams, options: CallOptions = {}): Promise<Response> {
    await this.authorizeOperation("session/events/follow", { sessionId: params.sessionId }, options);
    return super.openFollowSession(params, options);
  }

  private can(action: UniverseAction): boolean {
    return this.caller.actions.has(action);
  }

  needsPolicyBody(operation: string): boolean {
    return (operation === "session/start" && !(this.can("setSessionRetention") && this.can("configureSession") && this.can("useResource")))
      || ((operation === "session/runs/start" || operation === "session/config/put") && !this.can("configureSession"))
      || (operation === "session/runs/steer" && !this.can("stopSession"))
      || operation === "environments/ingress/put"
      || TEMPLATE_LOCK_BODIES.has(operation);
  }

  override async openDownload(operation: "blobs/read" | "vfs/workspaces/files/read", params: OperationParams<typeof operation>, options: DownloadOptions = {}): Promise<Response> {
    await this.authorizeOperation(operation, params as unknown as Record<string, unknown>, options);
    return super.openDownload(operation, params, options);
  }

  override async call<M extends ClientOperationId>(method: M, params: ClientOperationParams<M>, options: CallOptions = {}): Promise<ClientOperationResult<M>> {
    if (method.startsWith("platform/")) throw new GateRefusal(403, "Platform operations require the native organization authorization gate");
    const authorized = await this.authorizeOperation(method, params as unknown as Record<string, unknown>, options);
    return authorized.response !== undefined ? authorized.response as ClientOperationResult<M> : super.call(method, authorized.params as ClientOperationParams<M>, options);
  }

  /// The runtime can reserve a private row before session/start finishes
  /// setup and stamps its creator. Only the web first send may recover such
  /// a row, and only under an id we derive from the signed-in actor's intent.
  async startFirstSend(submissionId: string, setup: Omit<OperationParams<"session/start">, "sessionId">): Promise<SessionView> {
    // Authorize the same setup as an unnamed start, including any retention
    // and template policies. A client-selected target never reaches this path.
    const { params } = await this.authorizeOperation("session/start", { ...setup });
    const sessionId = firstSendSessionId(this.universeId, this.caller.actorId, submissionId, setup.engine?.type === "external");
    const owned = (session: SessionView) => session.access.createdBy?.kind === "actor"
      && session.access.createdBy.id === this.caller.actorId;
    try {
      const { session } = await super.call("session/read", { sessionId, runLimit: 1 });
      const unstamped = !session.access.createdBy && session.access.visibility === "restricted";
      if (session.id !== sessionId || (!unstamped && !owned(session))) {
        throw new GateRefusal(409, "Unable to recover this session.");
      }
    } catch (error) {
      // A workflow can fail before creating its row. Only session/start
      // can retry that bootstrap under the original id.
      if (!(error instanceof LightspeedApiError)
        || (error.kind !== "notFound" && error.kind !== "sessionBootstrapFailed")) throw error;
    }
    const started = await super.call("session/start", { ...params, sessionId });
    if (started.session.id !== sessionId) throw new GateRefusal(409, "Unable to recover this session.");
    // Use the ordinary visibility gate after setup. Even an Owner must be
    // the recorded creator before we hand the session back to the composer.
    const { session } = await this.call("session/read", { sessionId });
    if (session.id !== sessionId || !owned(session)) throw new GateRefusal(409, "Unable to recover this session.");
    return session;
  }

  async authorizeOperation(method: string, params: Record<string, unknown>, options: CallOptions = {}): Promise<{ params: Record<string, unknown>; response?: OperationResult<"transcriptions/read"> }> {
    if (method === "environments/ingress/put" && params.enabled && params.access === "public" && !this.allowAnonymousApplications) {
      throw new GateRefusal(403, "Anonymous application access is disabled for this deployment");
    }
    const required = memberMethodAction(method);
    if (!required) throw new GateRefusal(403, `${method} is not a universe operation`);
    // A shared vault is deployment state: through a universe, only its own vault.
    if (method in VAULT_METHOD_ACTIONS && !isOwnVault(params.vault, this.universeId)) {
      throw new GateRefusal(403, "members reach only the universe's own vault, named by the universe's id");
    }
    const feature = featureOfMethod(method);
    const off = feature && featureOff(this.features, feature);
    if (off) throw off;
    // Without configureSession, a configuration change or run override is
    // admitted only as a creator's model choice, checked once the session is read.
    const modelChoice = !this.can("configureSession") && (method === "session/config/put"
      || (method === "session/runs/start" && (params as unknown as OperationParams<"session/runs/start">).config != null));
    if (modelChoice && method === "session/config/put") {
      if (!this.can("chooseSessionModel")) throw new GateRefusal(403, `universe permission required: ${required}`);
    } else if (!this.can(required)) {
      throw new GateRefusal(403, `universe permission required: ${required}`);
    } else if (modelChoice && !this.can("chooseSessionModel")) {
      throw new GateRefusal(403, "universe permission required for run configuration overrides: configureSession");
    }
    if (method === "session/runs/steer" && params.queuedRunId != null && !this.can("stopSession")) {
      throw new GateRefusal(403, "universe permission required: stopSession");
    }
    if (REGISTRATION_KEY_MINTING.has(method) && !this.caller.mintsRegistrationKeys) {
      throw new GateRefusal(403, "only an Organization Admin may create or rotate registration keys on this deployment");
    }
    if (modelChoice && method === "session/config/put" && !record(params.config)) {
      throw new GateRefusal(403, MODEL_CHOICE_ONLY);
    }
    if (method === "session/start" && (params as OperationParams<"session/start">).engine?.type === "external" && !this.can("useResource")) {
      throw new GateRefusal(403, "universe permission required for an environment agent: useResource");
    }
    if (!this.can("configureSession") && method === "session/start") {
      requirePreparedSession(params as unknown as OperationParams<"session/start">);
    }
    const locked = lockTarget(method, params);
    if (locked) params = await this.requireUnmanaged(locked, params, options);
    await this.requireReadOnlyAttachments(editAttachmentsOf(method, params));
    // Draft transcriptions belong only to their creator, including for Owners.
    if (method === "transcriptions/read" || method === "transcriptions/cancel") {
      const transcriptionId = (params as unknown as OperationParams<"transcriptions/read">).transcriptionId;
      const response = await super.call("transcriptions/read", { transcriptionId }, options);
      const creator = response.transcription.createdBy;
      if (creator?.kind !== "actor" || creator.id !== this.caller.actorId) {
        throw new GateRefusal(403, "transcription belongs to another actor");
      }
      if (method === "transcriptions/read") return { params, response };
    }
    const privileged = this.can("accessPrivateSessions");
    if (method === "session/delete") {
      // Permanent deletion must use the separately authorized, audited purge route.
      params = { ...params, softDelete: true, ...(!privileged ? { sharedOnly: true } : {}) };
    }
    if (!this.can("setSessionRetention") && CREATION_OPERATIONS.has(method)) {
      const start = params as { deleteAfterCloseMs?: number | null };
      if (start.deleteAfterCloseMs != null) throw new GateRefusal(403, "universe permission required for deletion retention: setSessionRetention");
      // Explicit null also overrides profile-derived deletion schedules.
      params = { ...params, deleteAfterCloseMs: null };
    }
    if ((!privileged && SESSION_TARGET_OPERATIONS.has(method)) || modelChoice) {
      const session = await this.requireSession(method, (params as { sessionId?: string }).sessionId, options);
      if (modelChoice) params = this.requireModelChoice(method, params, session);
    }
    if (!privileged && method === "session/list") {
      params = { ...params, visibleTo: this.caller.actorId };
    }
    return { params };
  }

  /// Refuses a write to what a template manages in this universe: the change
  /// belongs in the template, which every install follows. Two writes stay
  /// open on a managed resource, each compared with the live record: setting
  /// a credential's value, and an MCP sign-in. Writes compared with a live
  /// record that has a revision are pinned to it, so that a template apply
  /// in between is not reverted.
  private async requireUnmanaged(target: LockTarget, params: Record<string, unknown>, options: CallOptions): Promise<Record<string, unknown>> {
    if (target.kind === "workspace") return this.requireUnownedWorkspace(target.workspaceId, target.allows, params, options);
    const owner = await this.lock.managedBy(target.kind, target.resourceId);
    if (!owner) return params;
    if (target.allows === "signIn") {
      const live = await absentAsUndefined(super.call("mcp/servers/read", { serverId: target.resourceId }, options));
      if (live && signInOnly(params.server, live.server)) return pinRevision(params, "expectedRevision", live.server.revision, "MCP server");
    } else if (target.allows === "value") {
      const live = await absentAsUndefined(super.call("credentials/read", { vault: this.universeId, credentialId: target.resourceId }, options));
      if (live && credentialValueOnly(params, live.credential)) return params;
    }
    throw new TemplateLockRefusal(lockMessage(target.kind, target.resourceId, owner), owner);
  }

  /// An owned workspace, open or managed, is neither deleted nor renamed; a
  /// managed one's head does not move, which covers every file write. An
  /// update of an owned workspace is pinned to the revision it was compared
  /// with, so that an apply that moves the head (or takes the workspace over)
  /// after the check makes it fail. An apply records its claim before it
  /// writes: a revision the caller pins was read before the owner is, and
  /// otherwise the head is read before the owner, so the owner found is never
  /// older than the head compared.
  private async requireUnownedWorkspace(workspaceId: string, allows: "nothing" | "update", params: Record<string, unknown>, options: CallOptions): Promise<Record<string, unknown>> {
    if (allows === "nothing") {
      const owner = await this.lock.workspaceOwner(workspaceId);
      if (owner) throw new TemplateLockRefusal(workspaceOwnedMessage(workspaceId, owner), owner);
      return params;
    }
    const readHead = async () => (await super.call("vfs/workspaces/read", { workspaceId }, options)).workspace;
    let workspace = params.expectedRevision == null ? await readHead() : undefined;
    const owner = await this.lock.workspaceOwner(workspaceId);
    if (!owner) return workspace ? pinRevision(params, "expectedRevision", workspace.revision, "workspace") : params;
    workspace ??= await readHead();
    const pinned = pinRevision(params, "expectedRevision", workspace.revision, "workspace");
    if (typeof params.displayName === "string" && params.displayName !== (workspace.displayName ?? null)) {
      throw new TemplateLockRefusal(workspaceOwnedMessage(workspaceId, owner), owner);
    }
    if (owner.contents === "managed" && params.snapshotRef !== workspace.headSnapshotRef) {
      throw new TemplateLockRefusal(lockMessage("workspace", workspaceId, owner), owner);
    }
    return pinned;
  }

  /// Refuses attaching a managed workspace with `edit`: its files follow
  /// its owner, so it is read-only for every session and profile.
  private async requireReadOnlyAttachments(workspaceIds: readonly string[]): Promise<void> {
    for (const workspaceId of new Set(workspaceIds)) {
      const owner = await this.lock.workspaceOwner(workspaceId);
      if (owner?.contents === "managed") throw new TemplateLockRefusal(managedAttachmentMessage(workspaceId, owner), owner);
    }
  }

  /// The visible session `method` targets, or undefined for a creation
  /// naming a session that does not exist yet.
  private async requireSession(method: string, sessionId: string | undefined, options: CallOptions): Promise<SessionView | undefined> {
    if (!sessionId) {
      if (CREATION_OPERATIONS.has(method)) return undefined;
      throw new GateRefusal(404, "session not found");
    }
    let session;
    try {
      session = (await super.call("session/read", { sessionId, runLimit: 1 }, options)).session;
    } catch (error) {
      if (error instanceof LightspeedApiError && error.kind === "notFound" && CREATION_OPERATIONS.has(method)) return undefined;
      throw error;
    }
    const access = session.access;
    const creator = access.createdBy?.kind === "actor" && access.createdBy.id === this.caller.actorId;
    const visible = CREATOR_OPERATIONS.has(method) ? creator : creator || access.visibility === "universe";
    if (!visible) throw new GateRefusal(404, "session not found");
    if (method === "session/delete" && !canDeleteSession(this.caller.actions, access.visibility === "universe")) {
      throw new GateRefusal(403, "deleting an unshared session requires accessPrivateSessions");
    }
    if (method === "session/close" && !canCloseSession(this.caller.actions, creator, access.visibility === "universe")) {
      throw new GateRefusal(403, "closing a shared session requires closeSharedSessions");
    }
    if (method === "session/rename" && !canRenameSession(this.caller.actions, creator, access.visibility === "universe")) {
      throw new GateRefusal(403, "universe permission required: controlSession");
    }
    return session;
  }

  /// A creator's model choice changes only the model on the session's route
  /// and the reasoning effort: as the session default through a
  /// configuration replacement pinned to the revision read here, or for one
  /// run as an override.
  private requireModelChoice(method: string, params: Record<string, unknown>, session: SessionView | undefined): Record<string, unknown> {
    if (!session) throw new GateRefusal(404, "session not found");
    // An environment agent has no core model configuration to choose from.
    if (session.engine === "external") throw new GateRefusal(403, MODEL_CHOICE_ONLY);
    const creator = session.access.createdBy?.kind === "actor" && session.access.createdBy.id === this.caller.actorId;
    if (!canChooseSessionModel(this.caller.actions, creator)) {
      throw new GateRefusal(403, "only the session's creator may change its model without configureSession");
    }
    const current = record(session.config) ?? {};
    if (method === "session/runs/start") {
      if (!isModelChoice(params.config, current, false)) throw new GateRefusal(403, MODEL_CHOICE_ONLY);
      return params;
    }
    const expected = params.expectedConfigRevision;
    if (expected != null && expected !== session.configRevision) {
      throw new GateRefusal(409, "session configuration changed; reload it and try again");
    }
    if (!isModelChoice(params.config, current, true)) throw new GateRefusal(403, MODEL_CHOICE_ONLY);
    return { ...params, expectedConfigRevision: session.configRevision };
  }
}

const MODEL_CHOICE_ONLY = "without configureSession, only the session's model and reasoning effort may change";

/// The params with `field` set to the revision the check compared against.
/// A caller that expected another revision is told to reload.
function pinRevision(params: Record<string, unknown>, field: string, revision: number, what: string): Record<string, unknown> {
  const expected = params[field];
  if (expected != null && expected !== revision) throw new GateRefusal(409, `the ${what} changed; reload it and try again`);
  return { ...params, [field]: revision };
}

/// A live read, or undefined when the runtime has no such record.
async function absentAsUndefined<T>(read: Promise<T>): Promise<T | undefined> {
  try {
    return await read;
  } catch (error) {
    if (error instanceof LightspeedApiError && error.kind === "notFound") return undefined;
    throw error;
  }
}

/** Whether `next` changes nothing but the model name on the session's
 * route and the reasoning effort. A replacement `document` must otherwise
 * equal the current configuration; a run override may carry nothing else. */
function isModelChoice(next: unknown, current: Record<string, unknown>, document: boolean): boolean {
  const config = record(next);
  if (!config || !sameModelRoute(config.model, current.model)) return false;
  const generation = record(config.generation);
  if (config.generation != null && !generation) return false;
  const effort = generation?.reasoningEffort;
  if (effort != null && typeof effort !== "string") return false;
  if (!document) {
    return Object.keys(config).every((key) => key === "model" || key === "generation")
      && Object.keys(generation ?? {}).every((key) => key === "reasoningEffort");
  }
  return isDeepStrictEqual(withoutModelChoice(config), withoutModelChoice(current));
}

/** A model may be left out (keeping the current one) or name another model
 * on the session's provider and API kind. */
function sameModelRoute(next: unknown, current: unknown): boolean {
  if (next == null) return true;
  const model = record(next);
  const route = record(current);
  return !!model && !!route
    && Object.keys(model).every((key) => key === "providerId" || key === "apiKind" || key === "model")
    && typeof model.model === "string" && model.model.length > 0
    && model.providerId === route.providerId && model.apiKind === route.apiKind;
}

/** A configuration without the fields a creator may choose; a generation
 * section left empty counts as absent. */
function withoutModelChoice(config: Record<string, unknown>): Record<string, unknown> {
  const { model: _model, generation, ...rest } = config;
  const { reasoningEffort: _effort, ...kept } = record(generation) ?? {};
  return Object.keys(kept).length ? { ...rest, generation: kept } : rest;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
}

/** Without configureSession, a session starts from a saved profile or the
 * universe defaults, without overrides, and unshared. */
function requirePreparedSession(params: OperationParams<"session/start">): void {
  if (params.integration !== undefined) {
    throw new GateRefusal(403, "universe permission required to create integrated sessions: configureSession");
  }
  const profile = params.profile;
  const defaultProfile = profile == null || (profile.kind === "inline"
    && profile.profile != null && Object.keys(profile.profile).length === 0
    && Object.keys(profile).every((key) => key === "kind" || key === "profile"));
  const namedProfile = profile?.kind === "named"
    && Object.keys(profile).every((key) => key === "kind" || key === "profileId");
  const allowedFields = new Set(["sessionId", "displayName", "profile", "access"]);
  const overrides = Object.entries(params).some(([key, value]) =>
    !allowedFields.has(key) && value !== undefined,
  );
  if ((!defaultProfile && !namedProfile) || overrides || params.access?.visibility === "universe") {
    throw new GateRefusal(403, "without configureSession, a session may only use the universe defaults or an existing profile, without overrides");
  }
}
