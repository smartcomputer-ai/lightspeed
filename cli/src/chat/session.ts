import {
  generateSubmissionId, LightspeedApiError, LightspeedTransportError, sameSessionDraft,
  type ActiveConfig, type AgentConfig, type ExternalSessionStartParams, type InteractionAction, type InteractionView, type LightspeedClient, type ModelConfig,
  type SessionDraftItemView, type SessionEventsReadResponse, type SessionEventView, type SessionFollowState, type SessionProfile, type SessionStartParams, type SessionView, type WorkspaceAccess,
} from "@lightspeed-ai/sdk";
import { consumeFollow, foldQuestions, isFollowDraft, runInProgress, TranscriptWindow, withFollowDrafts, type TranscriptEntry, type TranscriptState } from "@lightspeed-ai/transcript";
import { CliError, UsageError } from "../output.js";
import { answerValues } from "./answers.js";
import { defaultConfig, runConfig, type ChatSettings } from "./settings.js";
import { skillMessage } from "./skills.js";

const HISTORY_PAGE = 500;
const HISTORY_PAGES = 4;
const RETRY_MS = 1_000;
const MAX_RETRY_MS = 15_000;
const ROTATE_MS = 100;
const RUN_ENDS: ReadonlySet<SessionEventView["kind"]["type"]> = new Set(["runCompleted", "runFailed", "runCancelled"]);

/** Whether the live stream runs. "ended" means that trying again would not help. */
export type StreamState = { kind: "live" } | { kind: "retrying" | "ended"; message: string };

/** A message this chat sent that the transcript does not show yet. */
export interface PendingMessage {
  submissionId: string;
  text: string;
  /** The run it steers, instead of starting one. */
  steers?: string;
  /** That run ended before the message reached it. */
  missed?: true;
}

/** What a new session starts with. */
export interface ChatStart extends Pick<SessionStartParams, "profile" | "config" | "environment"> {
  /** An installed agent, instead of Lightspeed's own with the settings above. */
  external?: Pick<ExternalSessionStartParams, "agentId" | "environmentId" | "directory">;
}

export interface OpenOptions extends ChatStart {
  settings: ChatSettings;
  sessionId?: string;
  /** Open an existing session only; never create one under this ID. */
  existing?: boolean;
}

let sessions = 0;
/** Time-ordered and unique within this process, so a retried start finds the same session. */
export function newSessionId(external = false): string {
  return `${external ? "session_ext_" : "session_"}${Date.now()}_${process.pid}_${++sessions}`;
}

export function checkSessionId(value: string): string {
  if (value.length > 128 || !/^[A-Za-z0-9][A-Za-z0-9_.:-]*$/.test(value)) throw new CliError(`Invalid session ID "${value}"`);
  return value;
}

/**
 * One open session: its transcript, kept current by the live event stream, and
 * what a person can do in it. It draws nothing. `onChange` fires after every
 * change of what a reader sees, `onStream` when the live stream starts or fails.
 */
export class ChatSession {
  onChange: () => void = () => {};
  onStream: (state: StreamState) => void = () => {};

  private readonly window: TranscriptWindow;
  private readonly stopped = new AbortController();
  private readonly open = new Map<string, InteractionView>();
  private drafts: readonly SessionDraftItemView[] = [];
  /** Thinking and answers that stopped before they were complete. The runtime drops them; whoever read them should not lose them. */
  private unfinished: SessionDraftItemView[] = [];
  private cursor = 0;
  private waiting: PendingMessage[] = [];
  private view: { state: TranscriptState; entries: TranscriptEntry[] } | undefined;
  /** Older events exist that this chat did not load. */
  truncated = false;

  private constructor(
    readonly client: LightspeedClient,
    readonly id: string,
    readonly settings: ChatSettings,
    private session: SessionView,
  ) {
    this.window = new TranscriptWindow(id);
  }

  static async open(client: LightspeedClient, options: OpenOptions): Promise<ChatSession> {
    const id = options.sessionId === undefined ? newSessionId(options.external !== undefined) : checkSessionId(options.sessionId);
    // An installed agent is asked for only when the session is created, so its start has to fail if the session exists.
    const found = options.existing || options.sessionId !== undefined && !options.external && await exists(client, id);
    if (!found) await start(client, id, options);
    else if (options.profile || options.config || options.environment) {
      throw new UsageError(`Session ${id} exists already, and these options are for a new one. Change it with \`lightspeed session config put\` or \`lightspeed session environment set\`.`);
    }
    const page = await client.readEvents(id, { direction: "backward", limit: HISTORY_PAGE });
    // In this order, whatever changes after the session was read also arrives through the stream.
    const { session } = await client.readSession(id, { runLimit: 20 });
    const chat = new ChatSession(client, id, options.settings, session);
    chat.checkModel();
    await chat.load(page);
    return chat;
  }

  /** The committed transcript with live output on top. */
  get state(): TranscriptState { return this.current().state; }
  get entries(): readonly TranscriptEntry[] { return this.current().entries; }
  get pending(): readonly PendingMessage[] { return this.waiting; }
  /** Oldest first. A blocking interaction holds its run. */
  get interactions(): readonly InteractionView[] { return [...this.open.values()]; }
  get busy(): boolean { return runInProgress(this.window.state) || this.waiting.some(message => !message.steers); }
  get closed(): boolean { return this.window.state.closed || this.session.lifecycleStatus === "closed"; }
  get displayName(): string | undefined { return this.session.displayName ?? undefined; }
  get external(): boolean { return this.session.external != null; }

  /** The model of the next run. Its provider and API kind are fixed for the life of the session. */
  get model(): ModelConfig | undefined { return this.settings.model ?? this.sessionModel; }

  private get sessionModel(): ModelConfig | undefined {
    const active = this.session.activeConfig;
    if (!active) return undefined;
    const { providerId, apiKind, model } = active.model;
    return { providerId, apiKind, model };
  }

  get profile(): SessionView["profile"] { return this.session.profile; }
  /** Whether a change waits or was refused. Undefined for an installed agent. */
  get configStatus(): SessionView["configStatus"] { return this.session.configStatus; }
  /** Where the session works. */
  get environment(): ActiveConfig["environment"] { return this.session.external ?? this.session.activeConfig?.environment; }

  private current(): { state: TranscriptState; entries: TranscriptEntry[] } {
    if (!this.view) {
      const { runPhases } = this.window.state;
      const ended = this.unfinished.filter(({ runId }) => runPhases.get(runId) === "terminal");
      const state = withFollowDrafts(this.window.state, [...this.unfinished.filter(draft => !ended.includes(draft)), ...this.drafts]);
      this.view = { state, entries: withUnfinished(foldQuestions(state.entries), state, ended) };
    }
    return this.view;
  }

  private changed(): void {
    this.view = undefined;
    this.waiting = this.waiting.filter(message => !this.shown(message)).map(message =>
      message.steers && this.window.state.runPhases.get(message.steers) === "terminal" ? { ...message, missed: true } : message);
    this.onChange();
  }

  private shown({ submissionId, steers }: PendingMessage): boolean {
    const { state } = this.window;
    const id = (steers ? state.steeringBySubmission : state.runBySubmission).get(submissionId);
    if (id === undefined) return false;
    return (!steers && state.runPhases.get(id) === "terminal")
      || state.entries.some(entry => entry.kind === "message" && entry.role === "user"
        && (steers ? entry.steeringId === id : entry.runId === id && !entry.steering));
  }

  private checkModel(): void {
    const { model } = this.settings;
    if (model && this.sessionModel) requireRoute(this.sessionModel, model);
  }

  private async load(page: SessionEventsReadResponse): Promise<void> {
    this.cursor = page.headCursor?.seq ?? 0;
    this.window.append(page.events ?? []);
    for (let pages = 1; pages < HISTORY_PAGES && !page.complete && page.nextCursor; pages++) {
      page = await this.client.readEvents(this.id, { direction: "backward", limit: HISTORY_PAGE, before: page.nextCursor });
      this.window.prepend(page.events ?? []);
    }
    this.truncated = !page.complete;
    for (const interaction of this.session.pendingInteractions ?? []) this.open.set(interaction.interactionId, interaction);
    this.window.reconcile(this.session.runs ?? []);
    this.view = undefined;
  }

  /** Follow the session until `stop`, until it closes, or until the server refuses for good. */
  async follow(): Promise<void> {
    const { signal } = this.stopped;
    const readOne = (seq: number) => this.client.readEvents(this.id, { after: { seq }, limit: 1 });
    let retry = RETRY_MS;
    while (!signal.aborted && !this.window.state.closed) {
      try {
        const response = await this.client.openFollowSession({ sessionId: this.id, after: this.cursor }, { signal });
        this.onStream({ kind: "live" });
        retry = RETRY_MS;
        await consumeFollow(response.body!, this.cursor, readOne, (events, state) => {
          if (signal.aborted) return false;
          this.apply(events, state);
          return !this.window.state.closed;
        });
        // The server ends each stream after a while. That is no failure.
        await sleep(ROTATE_MS, signal);
      } catch (error) {
        if (signal.aborted) return;
        const permanent = error instanceof LightspeedApiError && error.status < 500 && error.status !== 408 && error.status !== 429;
        this.onStream({ kind: permanent ? "ended" : "retrying", message: errorText(error) });
        if (permanent) return;
        await sleep(retry, signal);
        retry = Math.min(retry * 2, MAX_RETRY_MS);
      }
    }
  }

  private apply(events: SessionEventView[], state: SessionFollowState): void {
    const before = this.drafts;
    this.cursor = state.cursor;
    this.drafts = state.drafts;
    this.track(events);
    this.window.append(events);
    this.unfinished = this.keepUnfinished(before);
    this.changed();
    if (events.some(({ kind }) => RUN_ENDS.has(kind.type))) void this.reread();
  }

  stop(): void { this.stopped.abort(); }

  /** Events do not carry everything a session shows, such as the name its agent gives it. */
  private async reread(): Promise<void> {
    try {
      const { session } = await this.client.readSession(this.id, { runLimit: 1 });
      if (this.stopped.signal.aborted) return;
      this.session = session;
      this.onChange();
    } catch { /* The next run brings another chance. */ }
  }

  private track(events: readonly SessionEventView[]): void {
    for (const { kind } of events) {
      if (kind.type === "interactionRequested") this.open.set(kind.interaction.interactionId, kind.interaction);
      else if (kind.type === "interactionResponded" || kind.type === "interactionExpired") this.open.delete(kind.interactionId);
      else if (RUN_ENDS.has(kind.type) && "runId" in kind) {
        for (const [id, interaction] of this.open) if (interaction.runId === kind.runId && interaction.blocking) this.open.delete(id);
      }
    }
  }

  /** Thinking and answers without a live draft that never became an entry. A new attempt at the same thing replaces them. */
  private keepUnfinished(before: readonly SessionDraftItemView[]): SessionDraftItemView[] {
    const { entries } = this.window.state;
    const candidates = [
      ...this.unfinished.filter(old => !before.some(draft => sameSessionDraft(old, draft))),
      ...before.filter(draft => draft.kind !== "tool" && draft.text.trim()),
    ];
    // An external agent's entry keeps the ID of its draft. Lightspeed's own names the turn instead.
    const committed = (draft: SessionDraftItemView) => entries.some(entry => draft.turnId
      ? (entry.kind === "message" && entry.role === "assistant" || entry.kind === "reasoning" && draft.kind === "reasoning")
        && entry.runId === draft.runId && entry.turnId === draft.turnId
      : entry.key === draft.itemId);
    return candidates.filter(draft => !this.drafts.some(live => live.kind === draft.kind && live.runId === draft.runId) && !committed(draft));
  }

  /** Start a run with this message. While another run is active, the session queues it. */
  async send(text: string): Promise<{ runId: string; submissionId: string }> {
    const submissionId = generateSubmissionId();
    const config = this.external ? undefined : runConfig(this.settings);
    return this.submit({ submissionId, text }, async () => {
      const { run } = await this.client.startRun(this.id, text, { submissionId, ...(config ? { config } : {}) });
      return { runId: run.id, submissionId };
    });
  }

  /** Give the active run a message, which the model sees at its next turn. */
  async steer(text: string): Promise<void> {
    const { activeRun } = this.window.state;
    if (!activeRun) throw new CliError("No run is active. Send the message normally to start one.");
    const submissionId = generateSubmissionId();
    await this.submit({ submissionId, text, steers: activeRun.runId }, () => this.client.steerRun(this.id, activeRun.runId, text, { submissionId }));
  }

  private async submit<T>(message: PendingMessage, request: () => Promise<T>): Promise<T> {
    this.waiting = [...this.waiting.filter(({ missed }) => !missed), message];
    this.changed();
    try {
      return await request();
    } catch (error) {
      this.waiting = this.waiting.filter(({ submissionId }) => submissionId !== message.submissionId);
      this.changed();
      throw error;
    }
  }

  /** Stop the newest queued run, or the active one. Queued runs go first, so stopping never starts the next message. */
  async interrupt(): Promise<void> {
    const { activeRun, queuedRuns } = this.window.state;
    const runId = queuedRuns.at(-1)?.runId ?? activeRun?.runId;
    if (!runId) throw new CliError("No run is active.");
    await this.client.cancelRun(this.id, runId);
  }

  /** Find an open interaction. Its ID may be left out while there is only one. */
  interaction(id?: string): InteractionView {
    if (id !== undefined) {
      const found = this.open.get(id);
      if (!found) throw new CliError(`Nothing open has the ID "${id}".`);
      return found;
    }
    const [only, ...others] = this.open.values();
    if (!only) throw new CliError("Nothing is waiting for a response.");
    if (others.length) throw new CliError(`${this.open.size} requests are open. Name one: ${[...this.open.keys()].join(", ")}`);
    return only;
  }

  async respond(interaction: InteractionView, action: InteractionAction, options: { answer?: string; note?: string } = {}): Promise<void> {
    const { interactionId } = interaction;
    const values = options.answer === undefined ? undefined : answerValues(interaction, options.answer);
    const { results: [result] } = await this.client.respondInteractions(this.id, {
      responses: [{ interactionId, action, ...(values ? { values } : {}), ...(options.note ? { note: options.note } : {}) }],
    });
    if (!result) throw new CliError("The server did not report a result for the response.");
    if (result.status === "failed") throw new CliError(`The response failed: ${result.failure?.message ?? "unknown reason"}`);
    this.open.delete(interactionId);
    this.changed();
  }

  async useSkill(skillId: string): Promise<void> {
    const { catalogs } = await this.client.listSessionSkills(this.id);
    const message = skillMessage(catalogs, skillId);
    await (this.window.state.activeRun ? this.steer(message) : this.send(message));
  }

  setModel(model: ModelConfig): void {
    if (this.external) throw new CliError("This session's agent manages its own model.");
    if (this.busy) throw new CliError("Wait for the current run before changing the model.");
    if (this.sessionModel) requireRoute(this.sessionModel, model);
    this.settings.model = model;
  }

  setEffort(effort: string | undefined): void {
    this.requireOwnGeneration("effort");
    if (effort === undefined) delete this.settings.effort;
    else this.settings.effort = effort;
  }

  setMaxTokens(maxTokens: number | undefined): void {
    this.requireOwnGeneration("token limit");
    if (maxTokens === undefined) delete this.settings.maxTokens;
    else this.settings.maxTokens = maxTokens;
  }

  private requireOwnGeneration(what: string): void {
    if (this.external) throw new CliError(`This session's agent manages its own ${what}.`);
  }

  /** Attach a workspace to the session's own configuration, replacing whatever has the same path. The next run sees it. */
  async attachWorkspace(workspaceId: string, path: string, access: WorkspaceAccess): Promise<void> {
    if (this.external) throw new CliError("Only sessions with an agent of Lightspeed can attach a workspace.");
    const { session: { profile, config, configRevision } } = await this.client.readSession(this.id, { runLimit: 1 });
    if (profile) throw new CliError(`This session uses the profile ${profile.profileId}. Attach the workspace there, or start a chat without a profile.`);
    const own: AgentConfig = config ?? {};
    if (own.environmentUse) throw new CliError("This session works on an environment. Connect the workspace to that instead, with `lightspeed environment workspace connect`.");
    const attached = [...(own.workspaces?.attached ?? []).filter(workspace => workspace.path !== path), { workspaceId, path, access }];
    await this.client.putSessionConfig(this.id, { expectedConfigRevision: configRevision, config: { ...own, workspaces: { ...own.workspaces, attached } } });
  }
}

/** Put what a run left unfinished where it ended. */
function withUnfinished(entries: TranscriptEntry[], state: TranscriptState, drafts: readonly SessionDraftItemView[]): TranscriptEntry[] {
  if (!drafts.length) return entries;
  return entries.flatMap(entry => {
    if (entry.kind !== "run-summary" || entry.status === "completed") return [entry];
    const own = drafts.filter(({ runId }) => runId === entry.runId);
    if (!own.length) return [entry];
    const left = withFollowDrafts({ ...state, entries: [] }, own).entries.filter(isFollowDraft);
    const note: TranscriptEntry = { kind: "marker", key: `unfinished-${entry.runId}`, text: "The answer above is unfinished and not part of the conversation.", tone: "muted" };
    return [...left, ...(own.some(({ kind }) => kind === "assistant") ? [note] : []), entry];
  });
}

async function exists(client: LightspeedClient, sessionId: string): Promise<boolean> {
  try {
    await client.readSession(sessionId, { runLimit: 1 });
    return true;
  } catch (error) {
    if (error instanceof LightspeedApiError && error.kind === "notFound") return false;
    throw error;
  }
}

async function start(client: LightspeedClient, sessionId: string, { settings, profile, config, environment, external }: OpenOptions): Promise<void> {
  if (external) {
    await client.startExternalSession({ sessionId, ...external });
    return;
  }
  if (profile && settings.model) await checkProfileModel(client, profile, settings.model);
  const source = profile ? { profile } : { config: config ? withModel(config, settings.model) : defaultConfig(settings, environment !== undefined) };
  const params: SessionStartParams = { sessionId, ...source, ...(environment ? { environment } : {}) };
  try {
    await client.startSession(params);
  } catch (error) {
    // Someone else has just created the session: a chat opens it as it is.
    if (error instanceof LightspeedApiError && error.kind === "conflict") return;
    throw error;
  }
}

/** The model of a profile, or the default that stands in for it, fixes the route of the session. Saying so first leaves no useless session behind. */
async function checkProfileModel(client: LightspeedClient, { profileId, revision }: SessionProfile, model: ModelConfig): Promise<void> {
  const { profile } = await client.readProfile(profileId, { revision });
  const used = profile.model ?? (await client.readModelDefaults()).defaults.agentRun;
  if (used && (used.providerId !== model.providerId || used.apiKind !== model.apiKind)) {
    throw new CliError(`The profile ${profileId} uses ${profile.model ? "" : "the universe's default model, from "}${used.providerId} (${used.apiKind}), so a session with it can only use other models from there.`);
  }
}

/** The model that was chosen beside a configuration without one fixes the route of the session, so it has to be part of it. */
function withModel(config: AgentConfig, model: ModelConfig | undefined): AgentConfig {
  return model ? { ...config, model } : config;
}

function requireRoute(pinned: ModelConfig, model: ModelConfig): void {
  if (pinned.providerId !== model.providerId || pinned.apiKind !== model.apiKind) {
    throw new CliError(`This session is fixed to ${pinned.providerId} (${pinned.apiKind}). Start a new chat with --provider, --api-kind and --model to use another one.`);
  }
}

export function errorText(error: unknown): string {
  if (error instanceof LightspeedTransportError && error.cause instanceof Error && error.cause.cause instanceof Error) {
    return `${error.message} (${error.cause.cause.message})`;
  }
  return error instanceof Error ? error.message : String(error);
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise(resolve => {
    const timer = setTimeout(done, ms);
    function done() { clearTimeout(timer); signal.removeEventListener("abort", done); resolve(); }
    signal.addEventListener("abort", done, { once: true });
  });
}
