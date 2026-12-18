/// In-memory state behind the browser demo. Fixtures fill it at boot, the
/// stub routes read and mutate it, and nothing survives a reload.
import { applyEvents, emptyTranscript } from "@/lib/sessions/transcript";
import { effectiveFeatures, mergeFeatureOverrides, type ApplicationView, type AuditEvent, type PlatformSettingKey, type FeatureOverrides, type MessageAttachment, type UniverseRole, type UniverseIconName, type UniverseIconColor, type OrganizationRole, type PlatformOperationResult, type TemplateApplyReport, type TemplateContent, type TemplateLinkView, type TemplateResourceKind, type TemplateWorkspaceContents, type EnvironmentProviderRuleView, type VaultRuleMode, type VaultRuleScope } from "@lightspeed-ai/platform-shared";
import type {
  BlobContent,
  EngineUniverse,
  Environment,
  EnvironmentCredential,
  EnvironmentRegistrationKey,
  EnvironmentTemplate,
  GitHubApp,
  McpOAuthFlow,
  McpServer,
  Member,
  ModelApiKindView,
  ModelOption,
  ModelListResponse,
  ModelDefaults,
  ProfileDocument,
  SecretCredential,
  SecretProvider,
  SecretsInventory,
  SessionSummary,
  SessionView,
  Universe,
  Vault,
  WorkspaceRow,
  WorkspaceTree,
} from "@/api";
import type {
  BotControllerSnapshot,
  BotEventView,
  BotTriggerView,
  BotView,
  ContextEntryView,
  DeploymentEnvironmentProviderView,
  InteractionFieldView,
  InteractionValue,
  RunFailureKindView,
  RunView,
  SessionEventView,
  SessionSummaryView,
  ToolCallDisplayView,
} from "@lightspeed-ai/sdk";

/// better-auth user shape as the client sees it (`admin` plugin fields
/// included); everything the demo user is.
export interface DemoUser {
  id: string;
  name: string;
  email: string;
  role: string;
  emailVerified: boolean;
  image: string | null;
  banned: boolean;
  createdAt: string;
  updatedAt: string;
}

/// One tool call inside a scripted assistant turn.
export interface DemoToolCall {
  toolId: string;
  name: string;
  arguments: Record<string, unknown>;
  display: ToolCallDisplayView;
  output: string;
  isError?: boolean;
}

/// A scripted assistant turn: optional thinking, optional tool batch, then
/// the reply. The engine simulation turns this into engine-shaped events.
export interface DemoTurn {
  thinking?: string;
  tools?: DemoToolCall[];
  text: string;
  /// How long the model generates before the turn lands (its tool calls,
  /// or its reply when it calls none); by default a second or so.
  thinkMs?: number;
  /// Runs once the turn's reply has landed (debug commands change state here).
  landed?: (at: number) => void;
  /// Parks the run on an MCP tool call that needs approval; the decision
  /// picks the turn that follows.
  approval?: {
    serverId: string;
    serverLabel: string;
    toolName: string;
    arguments: Record<string, unknown>;
    then: (approved: boolean) => DemoTurn;
  };
  /// The reply is the agent's own message as an external agent commits it
  /// (a Codex question states itself in its message before its form).
  external?: true;
  /// Asks a question that does not block once the turn lands: the run goes
  /// on, and the question stays open after it ends. An accepted answer
  /// steers the active run or starts a run, whose turn `answered` scripts.
  question?: {
    message: string;
    fields: InteractionFieldView[];
    answered?: (values: Record<string, InteractionValue>) => DemoTurn;
  };
  /// Fails the run after this turn instead of completing it.
  fail?: { kind: RunFailureKindView; message: string };
  /// Runs once the run has finished, whichever way.
  finished?: (run: RunView) => void;
}

/// What a debug message (`debug: …`) runs instead of the scripted reply:
/// a turn, or null for an ordinary message. Installed by the demo entry in
/// debug mode only.
export type DemoDebugHandler = (input: string, context: ResponderContext & { run: RunView }) => DemoTurn | null;

export interface ResponderContext {
  store: DemoStore;
  universe: UniverseState;
  session: SessionRecord;
  /// 1-based count of user turns in this session, for scripted sequences.
  turn: number;
}

/// Produces the assistant's turn for a user message.
export type DemoResponder = (input: string, context: ResponderContext) => DemoTurn;

export interface SessionRecord {
  view: SessionView;
  events: SessionEventView[];
  activeContext: { revision: number; entries: ContextEntryView[] };
  /// Lists the active context's entries on `session/read`, as the runtime
  /// does, which the chat's context repair reads. Seeded for the sessions
  /// that show a repair; the others keep the lighter view.
  showsContext?: boolean;
  /// Session-level custom instructions; null when only defaults apply.
  instructions: string | null;
  /// submissionId → run, so client retries dedupe like the engine.
  submissions: Map<string, RunView>;
  /// All detailed runs; `view.runs` carries the bounded summary shape.
  runs: Map<string, RunView>;
  /// Runs queued behind the active one.
  queue: Array<{ runId: string; begin: () => void; input: { text: string; media?: MessageAttachment[]; origin?: string } }>;
  /// Remember the original conversion even after the target finishes.
  queuedSteering: Map<string, { runId: string; steeringId: string }>;
  /// Steering admitted while a run is in flight; consumed at the run's
  /// next turn boundary, where the entry carries its steering source.
  steering: Array<{ text: string; steeringId: string; origin?: string; media?: MessageAttachment[] }>;
  timers: Set<ReturnType<typeof setTimeout>>;
  /// Long-poll wakers, notified on every appended event.
  waiters: Set<() => void>;
  /// User turns so far (drives scripted responders).
  turns: number;
  /// The session model as its universe's model list reports it, read when
  /// needed: fixtures fill the list after seeding their sessions.
  listedModel?: () => ModelOption | undefined;
  responder?: DemoResponder;
  /// Runs parked on an approval, each with what deciding it resumes.
  parked?: Map<string, (approved: boolean) => void>;
  /// Open questions with a scripted reply to their answer, by interaction id.
  questions?: Map<string, (values: Record<string, InteractionValue>) => DemoTurn>;
  /// The active run's next timed step: when it lands and how to move it
  /// sooner (see hurryRun).
  pendingStep?: { timer: ReturnType<typeof setTimeout>; dueAtMs: number; rearm: (delayMs: number) => void };
  /// Every step of the active run lands by then (see hurryRun).
  hurryUntilMs?: number;
  /// Called when someone opens the session (reads it); scripted sessions
  /// use it to react to being looked at.
  onOpen?: () => void;
}

export interface WorkspaceRecord {
  row: WorkspaceRow;
  manifest: WorkspaceTree["manifest"];
}

/// A trigger as the demo keeps it: the core view plus the secrets the core
/// stores beside it. The bot routes serve the view without them and the
/// secrets from their own route, like the core does.
export type StoredBotTrigger = BotTriggerView & {
  /// Webhook triggers: the ingest path including its URL token.
  ingestPath?: string | null;
};

export interface BotRecord {
  /// Core wire shape; `eventSeq` is recomputed from `events` when served.
  bot: BotView;
  /// Keyed by `triggerId`.
  triggers: Map<string, StoredBotTrigger>;
  /// Newest last; `seq` is the bot's #N.
  events: BotEventView[];
  /// The controller's live snapshot (core wire shape).
  state: BotControllerSnapshot;
  /// Sub-agent sessions delegated under the bot's sessions.
  descendants: SessionSummaryView[];
}

/// Where a shared vault applies; `organizationId` is set for, and only for,
/// the organization scope.
export interface DemoVaultRule {
  scope: VaultRuleScope;
  organizationId: string | null;
  mode: VaultRuleMode;
  position: number;
}

/// A shared vault: its view, what it holds as non-secret views, and its rules.
export interface DemoVault {
  view: Vault;
  providers: SecretProvider[];
  credentials: SecretCredential[];
  rules: DemoVaultRule[];
}

/// A template as the demo keeps it: its content, its rules and the hash of
/// its sections. Links and ownership live on each universe.
export interface DemoTemplate {
  id: string;
  handle: string;
  content: TemplateContent;
  rules: DemoTemplateRule[];
  contentHash: string;
  updatedBy: string | null;
  updatedAt: string;
}

/// Where a template applies; `organizationId` is set for, and only for, the
/// organization scope. A `starter` rule hands the template out as a copy
/// instead of installing it.
export interface DemoTemplateRule {
  scope: VaultRuleScope;
  organizationId: string | null;
  mode: VaultRuleMode;
  takeOver: boolean;
  starter: boolean;
}

/// The applied state of one link between a template and a universe.
/// `starter` is the way the link was last set up: a copy, or an install
/// whose resources the template manages.
export interface DemoTemplateLink {
  status: TemplateLinkView["status"];
  starter: boolean;
  appliedHash: string | null;
  appliedAt: string | null;
  attempts: number;
  report: TemplateApplyReport | null;
}

/// One row of a universe's ownership record: the template that manages a
/// resource, and the hash of the entry it last wrote there. A workspace row
/// keeps what the declaration it applied said of the workspace's contents.
export interface DemoOwnedResource {
  kind: TemplateResourceKind;
  resourceId: string;
  /// For a workspace: managed (read-only, deleted on removal) or open
  /// (written freely, released on removal).
  contents?: TemplateWorkspaceContents;
  templateId: string;
  entryHash: string;
  /// The revision the write returned, for kinds that have one.
  revision: number | null;
}

export type DemoApplication = Omit<ApplicationView, "canManage">;

export interface UniverseState {
  universe: Universe;
  /// The offered templates the universe's Owners linked, by template id.
  templateChoices: Map<string, { takeOver: boolean }>;
  /// Applied state per linked template, by template id.
  templateLinks: Map<string, DemoTemplateLink>;
  /// Which installed template manages which of the universe's resources.
  templateResources: DemoOwnedResource[];
  /// The offered vaults the universe's admins chose, by id, in order. The
  /// vaults it uses follow from these and the vaults' rules.
  vaultChoices: string[];
  /// The feature switches set away from their default, as the Platform
  /// stores them; `universe.features` is what they add up to.
  featureOverrides: FeatureOverrides;
  members: Member[];
  /// Universe keys as core lists them.
  profiles: Map<string, ProfileDocument>;
  sessions: Map<string, SessionRecord>;
  /// Called once, the first time someone lists the universe's sessions.
  onSessionsViewed?: () => void;
  workspaces: Map<string, WorkspaceRecord>;
  environments: Map<string, Environment>;
  /// Registration keys (core wire shape) with the secret the demo minted,
  /// so a revoke or a re-mint can behave like the real gateway.
  registrationKeys: EnvironmentRegistrationKey[];
  providerChoices: string[];
  environmentTemplates: EnvironmentTemplate[];
  environmentCredentials: EnvironmentCredential[];
  mcpServers: Map<string, McpServer>;
  oauthFlows: Map<string, McpOAuthFlow>;
  secrets: SecretsInventory;
  githubApps: GitHubApp[];
  models: ModelListResponse;
  modelDefaults: ModelDefaults;
  bots: Map<string, BotRecord>;
  /// Fallback responder for sessions without their own script.
  responder: DemoResponder;
}

export interface UniverseInit {
  id?: string;
  handle: string;
  name: string;
  icon?: UniverseIconName;
  iconColor?: UniverseIconColor;
  lightspeedUniverseId?: string;
  /// Membership role of the demo user; null = platform admin browsing.
  role?: UniverseRole | null;
  createdAt?: string;
  responder?: DemoResponder;
  /// Feature switches to start with. A universe created in the demo has
  /// none, like a new one on the Platform; the seeded universes switch on
  /// what their story shows.
  features?: FeatureOverrides;
}

export const DEFAULT_INSTRUCTIONS = "You are a helpful assistant.";

const fallbackResponder: DemoResponder = (input) => ({
  text: `This is the Lightspeed demo — replies are scripted, not generated. You said:\n\n> ${input.slice(0, 300)}`,
});

/// What each agent API kind's adapter can send as a reasoning effort, as
/// `models/list` reports it; offered for models whose own efforts are
/// unknown.
export const DEMO_API_KIND_EFFORTS: ModelApiKindView[] = [
  { apiKind: "openai:responses", reasoningEfforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max"] },
  { apiKind: "openai:completions", reasoningEfforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max"] },
  { apiKind: "anthropic:messages", reasoningEfforts: ["none", "low", "medium", "high", "xhigh", "max"] },
];

export class DemoStore {
  readonly auditEvents: AuditEvent[] = [];
  readonly deletedSessions = new Map<string, { record: SessionRecord; deletedAtMs: number }>();
  readonly users = new Map<string, DemoUser>();
  readonly organizations = new Map<string, PlatformOperationResult<"platform/organizations/read">["organization"]>();
  readonly organizationMemberships = new Map<string, Map<string, OrganizationRole>>();
  readonly serviceUsers = new Map<string, PlatformOperationResult<"platform/organizations/service-users/list">["serviceUsers"][number]>();
  readonly serviceUserGrants = new Map<string, PlatformOperationResult<"platform/universes/grants/list">["grants"]>();
  /// Platform settings changed in the demo; the rest use their defaults.
  readonly platformSettings = new Map<PlatformSettingKey, boolean | number>();
  currentUser: DemoUser;
  readonly universes = new Map<string, UniverseState>();
  /// Engine universes no platform row links to (admin reconcile view).
  readonly orphanEngineUniverses: EngineUniverse[] = [];
  providerRules: EnvironmentProviderRuleView[] = [];
  readonly environmentProviders = new Map<string, DeploymentEnvironmentProviderView>();
  /// Shared vaults, by id. The demo starts with none.
  readonly vaults = new Map<string, DemoVault>();
  /// Templates, by id.
  readonly templates = new Map<string, DemoTemplate>();
  /// Deployment keys; universe keys live on their universe.
  readonly blobs = new Map<string, BlobContent>();
  /// Published applications, by id, as the Platform stores them: who may
  /// manage one is worked out per request.
  readonly applications = new Map<string, DemoApplication>();
  readonly defaultInstructionsRef: string;
  /// Debug commands (`debug: …` messages); see debug-commands.ts.
  debug?: DemoDebugHandler;
  private readonly counters = new Map<string, number>();

  constructor(currentUser: DemoUser) {
    this.currentUser = currentUser;
    this.users.set(currentUser.id, currentUser);
    this.defaultInstructionsRef = this.putText(DEFAULT_INSTRUCTIONS);
  }

  /// Counter ids (`prefix-<n>`): readable and stable within one page load.
  nextId(prefix: string): string {
    const next = (this.counters.get(prefix) ?? 0) + 1;
    this.counters.set(prefix, next);
    return `${prefix}-${next}`;
  }

  putText(text: string): string {
    return this.putBytes(new TextEncoder().encode(text));
  }

  /// Seeded text is stored under a digest-shaped reference, so blob pages
  /// address it the way they address real content. Uploads compute a real
  /// SHA-256 instead; a counter padded to 64 hex digits never collides with one.
  putBytes(bytes: Uint8Array): string {
    const blobRef = `sha256:${this.nextId("blob").slice("blob-".length).padStart(64, "0")}`;
    this.blobs.set(blobRef, { blobRef, bytes: bytes.length, bytesBase64: bytesToBase64(bytes) });
    return blobRef;
  }

  readText(blobRef: string): string | null {
    const blob = this.blobs.get(blobRef);
    return blob ? base64ToText(blob.bytesBase64) : null;
  }

  universe(id: string | undefined): UniverseState | null {
    return id ? (this.universes.get(id) ?? null) : null;
  }

  universeByHandle(handle: string): UniverseState | null {
    for (const state of this.universes.values()) {
      if (state.universe.handle === handle) return state;
    }
    return null;
  }

  addUniverse(init: UniverseInit): UniverseState {
    const id = init.id ?? crypto.randomUUID();
    const createdAt = init.createdAt ?? new Date().toISOString();
    const role = init.role === undefined ? "owner" : init.role;
    const state: UniverseState = {
      universe: {
        id,
        lightspeedUniverseId: init.lightspeedUniverseId ?? crypto.randomUUID(),
        name: init.name,
        icon: init.icon ?? "orbit",
        iconColor: init.iconColor ?? "default",
        organizationId: "demo-organization",
        organizationRole: "admin",
        protected: false,
        expiresAtMs: null,
        handle: init.handle,

        status: "active",
        createdAt,
        role,
        features: effectiveFeatures(init.features),
      },
      featureOverrides: mergeFeatureOverrides({}, init.features ?? {}),
      vaultChoices: [],
      templateChoices: new Map(),
      templateLinks: new Map(),
      templateResources: [],
      members: [],
      profiles: new Map(),
      sessions: new Map(),
      workspaces: new Map(),
      environments: new Map(),
      registrationKeys: [],
      providerChoices: [],
      environmentTemplates: [],
      environmentCredentials: [],
      mcpServers: new Map(),
      oauthFlows: new Map(),
      secrets: { providers: [], credentials: [] },
      githubApps: [],
      models: { models: [], providers: [], apiKinds: DEMO_API_KIND_EFFORTS },
      modelDefaults: { revision: 0, agentRun: null, speechToText: null },
      bots: new Map(),
      responder: init.responder ?? fallbackResponder,
    };
    if (role) {
      state.members.push({
        id: this.nextId("member"),
        userId: this.currentUser.id,
        role,
        email: this.currentUser.email,
        name: this.currentUser.name,
        createdAt,
      });
    }
    this.universes.set(id, state);
    return state;
  }

  /// Engine-side inventory for every platform universe (admin reconcile).
  engineView(state: UniverseState): EngineUniverse {
    let lastActivityAtMs: number | null = null;
    let blobBytes = 0;
    for (const session of state.sessions.values()) {
      lastActivityAtMs = Math.max(lastActivityAtMs ?? 0, session.view.updatedAtMs);
      blobBytes += session.events.length * 640;
    }
    for (const workspace of state.workspaces.values()) blobBytes += workspace.row.bytes;
    return {
      universeId: state.universe.lightspeedUniverseId,
      handle: state.universe.handle,
      sessions: state.sessions.size,
      workspaces: state.workspaces.size,
      profiles: state.profiles.size,
      blobBytes,
      createdAtMs: Date.parse(state.universe.createdAt),
      lastActivityAtMs,
    };
  }
}

export function basicSessionSummary(record: SessionRecord): SessionSummary {
  const view = record.view;
  return {
    id: view.id,
    engine: view.engine,
    ...(view.externalAgentId ? { externalAgentId: view.externalAgentId } : {}),
    displayName: view.displayName ?? null,
    ...(view.displayNameSource ? { displayNameSource: view.displayNameSource } : {}),
    metadata: view.metadata ?? {},
    createdAtMs: view.createdAtMs,
    updatedAtMs: view.updatedAtMs,
    closedAtMs: view.closedAtMs ?? null,
    lifecycleStatus: view.lifecycleStatus === "closed" ? "closed" : "open",
    retention: view.retention,
    lifecycleControlled: view.lifecycleControlled,
    origin: view.origin ?? null,
    access: view.access,
    activity: view.activity,
  };
}

export function sessionSummary(record: SessionRecord): SessionSummary {
  const view = record.view;
  const lastMessagePreview = lastMessagePreviewOf(record.events);
  const lastRun = lastRunOf(record);
  return {
    ...basicSessionSummary(record),
    ...(lastMessagePreview ? { lastMessagePreview } : {}),
    ...(view.executionFailure ? { executionFailure: view.executionFailure } : {}),
    ...(lastRun ? { lastRun } : {}),
    ...(view.activeEnvironmentId ? { activeEnvironmentId: view.activeEnvironmentId } : {}),
  };
}

/// The run that ended last, as the core summary reports it: the session
/// list marks a failed one.
function lastRunOf(record: SessionRecord): SessionSummary["lastRun"] {
  let last: RunView | undefined;
  for (const run of record.runs.values()) {
    if (run.finishedAtMs == null || !(run.status === "completed" || run.status === "cancelled" || run.status === "failed")) continue;
    if (!last || run.finishedAtMs >= last.finishedAtMs!) last = run;
  }
  return last ? { runId: last.id, status: last.status, finishedAtMs: last.finishedAtMs! } : null;
}

const PREVIEW_LIMIT = 200;

/// The latest user or agent message of a session as one line of plain text:
/// what the session list shows under each title. Read from the same
/// transcript the session page draws, so it matches the last bubble.
export function lastMessagePreviewOf(events: SessionRecord["events"]): string | undefined {
  const entries = applyEvents(emptyTranscript(), events).entries;
  for (let index = entries.length - 1; index >= 0; index--) {
    const entry = entries[index]!;
    if (entry.kind !== "message") continue;
    const text = plainLine(entry.text);
    if (text) return text.length > PREVIEW_LIMIT ? `${text.slice(0, PREVIEW_LIMIT - 1).trimEnd()}…` : text;
  }
  return undefined;
}

/// Markdown reduced to the words: code blocks dropped, links to their text,
/// emphasis, headings, quotes and list markers removed, lines joined.
/// Underscores stay, so snake_case names survive.
function plainLine(markdown: string): string {
  return markdown
    .replace(/```[\s\S]*?(```|$)/g, " ")
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/^\s{0,3}(#{1,6}\s+|>\s?|[-*+]\s+|\d+[.)]\s+)/gm, "")
    .replace(/(\*\*|~~|\*|`)/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

export function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

export function base64ToBytes(base64: string): Uint8Array {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export function textToBase64(text: string): string {
  return bytesToBase64(new TextEncoder().encode(text));
}

export function base64ToText(base64: string): string {
  return new TextDecoder().decode(base64ToBytes(base64));
}
