/// Engine simulation: sessions, runs, and the event log the transcript
/// tail reads. Shapes follow the generated `@lightspeed-ai/sdk`
/// contract so the real transcript reducer renders them unchanged.
import type {
  Attribution,
  ContextEntryView,
  ContextMessageRoleView,
  ContextEntrySourceView,
  ContextRemovalReason,
  EventJoinsView,
  InteractionAction,
  InteractionValue,
  InteractionView,
  ModelConfig,
  LlmUsageView,
  RunAcceptedSourceView,
  ResourceAccessSummary,
  RunFailureKindView,
  RunStartSource,
  RunSummaryView,
  RunView,
  SessionEventKindView,
  SessionEventView,
  SessionEventsReadResponse,
  ToolCallEventView,
} from "@lightspeed-ai/sdk";
import type { MessageAttachment } from "@lightspeed-ai/platform-shared";
import type { SessionIntegration, SessionOrigin, SessionView } from "@/api";
import type {
  DemoResponder,
  DemoStore,
  DemoToolCall,
  DemoTurn,
  SessionRecord,
  UniverseState,
} from "./store";

/// A session's or bot's audience in seeded demo data: shared with the
/// universe, created by the demo user.
export function demoAccess(): ResourceAccessSummary {
  return { visibility: "universe", createdBy: { kind: "actor", id: "user-ada" } };
}

export const DEFAULT_MODEL: ModelConfig = {
  providerId: "anthropic",
  apiKind: "anthropic:messages",
  model: "claude-opus-5",
};

export const DEFAULT_INSTRUCTIONS_KEY = "instructions.000.default";
export const PROFILE_INSTRUCTIONS_KEY = "instructions.050.profile";

// ---------------------------------------------------------------------------
// Events and context entries
// ---------------------------------------------------------------------------

export function pushEvent(
  session: SessionRecord,
  kind: SessionEventKindView,
  joins: EventJoinsView = {},
  observedAtMs = Date.now(),
): SessionEventView {
  const seq = (session.events.at(-1)?.cursor.seq ?? 0) + 1;
  const event: SessionEventView = {
    cursor: { seq },
    joins,
    kind,
    observedAtMs,
    sessionId: session.view.id,
  };
  session.events.push(event);
  if (observedAtMs > session.view.updatedAtMs) session.view.updatedAtMs = observedAtMs;
  for (const wake of [...session.waiters]) wake();
  return event;
}

/// The origin the bot controller stamps on a delivered event's message, so
/// the transcript shows it as an event band rather than a typed message.
export const EVENT_ORIGIN = "event";

/// Scripted histories hand in the delivered text of an event as the run's
/// input; the hosted controller would have stamped its origin, so the demo
/// derives it from the delivered header line.
export function inputOrigin(text: string): string | undefined {
  return text.startsWith("── event #") ? EVENT_ORIGIN : undefined;
}

/// Who the API boundary records as asking: the signed-in member a `user:`
/// origin names. Other input (bot events, answers) carries no requester here.
function requesterOf(origin: string | undefined): Attribution | null {
  return origin?.startsWith("user:") ? { kind: "actor", id: origin.slice(5) } : null;
}

/// Fixture history: the member who sent it, the demo user unless named;
/// a delivered bot event has no requester.
function historyRequester(store: DemoStore, origin: string | undefined, by: string | undefined): Attribution | null {
  return origin === EVENT_ORIGIN ? null : { kind: "actor", id: by ?? store.currentUser.id };
}

export function contextMessage(
  id: string,
  role: ContextMessageRoleView,
  text: string,
  source?: ContextEntrySourceView,
  origin?: string,
): ContextEntryView {
  return {
    id,
    content: { blobRef: `blob:${id}`, mime: "text/plain", providerKind: null },
    kind: { type: "message", role },
    text,
    ...(source ? { source } : {}),
    ...(origin ? { origin } : {}),
  } as ContextEntryView;
}

/// A user image or document the composer attached: the blob is the content
/// and the preview names the file, the way the runtime admits media input.
export function contextMedia(
  id: string,
  attachment: MessageAttachment,
  source?: ContextEntrySourceView,
  origin?: string,
): ContextEntryView {
  const hex = attachment.blobRef.slice(attachment.blobRef.indexOf(":") + 1);
  const textDocument = attachment.kind === "document" && attachment.mime !== "application/pdf";
  return {
    id,
    content: {
      blobRef: attachment.blobRef,
      mime: attachment.mime,
      providerKind: null,
      // Text documents reach the model as text; the runtime gives only
      // images and PDFs a media handle.
      ...(textDocument ? {} : { mediaHandle: `media:${hex.slice(0, 12)}` }),
    },
    kind: { type: "message", role: "user" },
    preview: `[${attachment.kind}: ${attachment.name}]`,
    ...(source ? { source } : {}),
    ...(origin ? { origin } : {}),
  } as ContextEntryView;
}

/// Context entries for one user input: its attachments, then its text.
function inputEntries(
  store: DemoStore,
  text: string,
  media: readonly MessageAttachment[],
  source: ContextEntrySourceView,
  origin?: string,
): ContextEntryView[] {
  return [
    ...media.map((attachment, index) =>
      contextMedia(store.nextId("entry"), attachment, { ...source, inputIndex: index } as ContextEntrySourceView, origin)),
    ...(text.trim()
      ? [contextMessage(store.nextId("entry"), "user", text, { ...source, inputIndex: media.length } as ContextEntrySourceView, origin)]
      : []),
  ];
}

/// What a scripted responder reads for an input with attachments.
function responderText(text: string, media: readonly MessageAttachment[]): string {
  if (!media.length) return text;
  const names = media.map((attachment) => attachment.name).join(", ");
  return text.trim() ? `${text}\n\n(Attached: ${names})` : `(Attached: ${names})`;
}

export function contextToolCall(id: string, callId: string, name: string): ContextEntryView {
  return { id, content: { blobRef: `blob:${id}`, mime: "text/plain", providerKind: null }, kind: { type: "toolCall", callId, name } } as ContextEntryView;
}

export function contextToolResult(
  id: string,
  callId: string,
  output: string,
  isError = false,
): ContextEntryView {
  return {
    id,
    content: { blobRef: `blob:${id}`, mime: "text/plain", providerKind: null },
    kind: { type: "toolResult", callId, isError },
    text: output,
  } as ContextEntryView;
}

export function contextReasoning(id: string, text: string): ContextEntryView {
  return { id, content: { blobRef: `blob:${id}`, mime: "text/plain", providerKind: null }, kind: { type: "reasoningState" }, text };
}

/// Applies entries to the active context and records the event.
export function applyEntries(
  session: SessionRecord,
  entries: ContextEntryView[],
  joins: EventJoinsView = {},
  at = Date.now(),
): SessionEventView {
  // Entry provenance is read independently of event joins, including when
  // matching the recorded final output to its run in the transcript.
  const { runId, turnId, toolBatchId } = joins;
  if (runId && turnId) {
    entries = entries.map((entry): ContextEntryView => {
      if (entry.source) return entry;
      switch (entry.kind.type) {
        case "message":
          return entry.kind.role === "assistant"
            ? { ...entry, source: { type: "assistantOutput", runId, turnId } }
            : entry;
        case "toolCall":
          return { ...entry, source: { type: "assistantOutput", runId, turnId } };
        case "reasoningState":
          return { ...entry, source: { type: "reasoning", runId, turnId } };
        case "toolResult":
          return { ...entry, source: { type: "tool", runId, turnId, batchId: toolBatchId } };
        default:
          return entry;
      }
    });
  }
  const baseRevision = session.activeContext.revision;
  const revision = baseRevision + 1;
  session.activeContext.revision = revision;
  session.activeContext.entries.push(...entries);
  refreshDemoCompactionView(session);
  const run = joins.runId ? session.runs.get(joins.runId) : undefined;
  if (run) run.entries = [...(run.entries ?? []), ...entries];
  return pushEvent(session, { type: "contextEntriesApplied", baseRevision, revision, entries }, joins, at);
}

/// Commit an external agent's conversation entries the way the projection
/// does: the run's input, then the agent's output. They never enter the
/// session's model context; the external agent keeps its own.
function commitExternalEntries(
  session: SessionRecord,
  entries: ContextEntryView[],
  joins: EventJoinsView,
  at = Date.now(),
): SessionEventView {
  const run = joins.runId ? session.runs.get(joins.runId) : undefined;
  if (run) run.entries = [...(run.entries ?? []), ...entries];
  return pushEvent(session, { type: "externalEntriesCommitted", entries }, joins, at);
}

export function readEvents(
  session: SessionRecord,
  after: number | null,
  limit = 200,
): SessionEventsReadResponse {
  const from = after ?? 0;
  const pending = session.events.filter((event) => event.cursor.seq > from);
  const events = pending.slice(0, limit);
  return {
    events,
    nextCursor: events.at(-1)?.cursor ?? null,
    headCursor: session.events.at(-1)?.cursor ?? null,
    complete: pending.length <= limit,
  };
}

/// Long-poll: resolves as soon as an event lands after `after`, or when
/// `waitMs` elapses, or when the client aborts.
export async function waitForEvents(
  session: SessionRecord,
  after: number | null,
  limit: number,
  waitMs: number,
  signal?: AbortSignal | null,
): Promise<SessionEventsReadResponse> {
  const first = readEvents(session, after, limit);
  if (first.events?.length || waitMs <= 0 || signal?.aborted) return first;
  await new Promise<void>((resolve) => {
    const done = () => {
      session.waiters.delete(done);
      clearTimeout(timer);
      signal?.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, Math.min(waitMs, 25_000));
    session.waiters.add(done);
    signal?.addEventListener("abort", done);
  });
  return readEvents(session, after, limit);
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

export interface NewSessionInit {
  external?: Omit<Extract<SessionEventKindView, { type: "externalSessionOpened" }>, "type">;
  /// Descriptive key/value metadata stamped at creation.
  metadata?: Record<string, string>;
  id?: string;
  displayName?: string | null;
  displayNameSource?: SessionView["displayNameSource"];
  config?: Record<string, unknown>;
  lifecycleControlled?: boolean;
  integration?: SessionIntegration | null;
  origin?: SessionOrigin | null;
  activeEnvironmentId?: string | null;
  instructions?: string | null;
  createdAtMs?: number;
  deleteAfterCloseMs?: number | null;
  /// Who sees a root session; seeded work defaults to shared. A sub-agent's
  /// session follows its root.
  access?: ResourceAccessSummary;
  responder?: DemoResponder;
}

export function newSession(
  store: DemoStore,
  universe: UniverseState,
  init: NewSessionInit = {},
): SessionRecord {
  const at = init.createdAtMs ?? Date.now();
  const id = init.id ?? store.nextId("session");
  const config = init.external ? { type: "external", options: {} } : init.config ?? { model: { ...DEFAULT_MODEL } };
  const retentionRootSessionId = init.origin
    ? universe.sessions.get(init.origin.parentSessionId)?.view.retention.rootSessionId ?? id
    : id;
  const access = retentionRootSessionId === id
    ? init.access ?? demoAccess()
    : universe.sessions.get(retentionRootSessionId)?.view.access ?? demoAccess();
  const view: SessionView = {
    id,
    ...(init.external ? {
      engine: "external", externalAgentId: init.external.agentId, supportsSteering: init.external.agentId === "echo",
      ...(init.external.cwd ? { externalCwd: init.external.cwd } : {}),
    } : {}),
    access,
    activity: "idle",
    displayName: init.displayName ?? null,
    ...(init.displayName && init.displayNameSource ? { displayNameSource: init.displayNameSource } : {}),
    metadata: init.metadata ?? {},
    createdAtMs: at,
    updatedAtMs: at,
    closedAtMs: null,
    lifecycleStatus: "open",
    retention: {
      rootSessionId: retentionRootSessionId,
      deleteAfterCloseMs: retentionRootSessionId === id
        ? init.deleteAfterCloseMs ?? null
        : universe.sessions.get(retentionRootSessionId)?.view.retention.deleteAfterCloseMs ?? null,
      deleteAtMs: null,
    },
    lifecycleControlled: init.lifecycleControlled ?? false,
    activeEnvironmentId: init.external?.environmentId ?? init.activeEnvironmentId ?? null,
    config,
    configRevision: 0,
    integration: init.integration ?? null,
    origin: init.origin ?? null,
    runs: [],
  };
  const record: SessionRecord = {
    view,
    listedModel: () => {
      const model = modelOf(view.config);
      return model ? universe.models.models?.find((option) =>
        option.providerId === model.providerId && option.apiKind === model.apiKind && option.model === model.model) : undefined;
    },
    events: [],
    activeContext: { revision: 0, entries: [] },
    instructions: null,
    submissions: new Map(),
    runs: new Map(),
    queue: [],
    queuedSteering: new Map(),
    steering: [],
    timers: new Set(),
    waiters: new Set(),
    turns: 0,
    responder: init.responder,
  };
  setInstructions(store, record, init.instructions ?? null);
  universe.sessions.set(id, record);
  pushEvent(record, init.external
    ? { type: "externalSessionOpened", ...init.external }
    : { type: "sessionOpened", model: modelOf(config) }, {}, at);
  return record;
}

export function modelOf(config: Record<string, unknown> | null | undefined): ModelConfig | null {
  const model = config?.model;
  if (!model || typeof model !== "object") return null;
  const { providerId, apiKind, model: name } = model as Partial<ModelConfig>;
  return providerId && apiKind && name ? { providerId, apiKind, model: name } : null;
}

/// Rebuilds the instruction entries: the default one always, plus the
/// profile-keyed one when custom text is set.
export function setInstructions(store: DemoStore, session: SessionRecord, text: string | null): void {
  const retained = session.activeContext.entries.filter(
    (entry) => entry.key !== DEFAULT_INSTRUCTIONS_KEY && entry.key !== PROFILE_INSTRUCTIONS_KEY,
  );
  const instructions: ContextEntryView[] = [
    {
      id: "default-instructions",
      key: DEFAULT_INSTRUCTIONS_KEY,
      kind: { type: "instructions" },
      content: { blobRef: store.defaultInstructionsRef, mime: "text/plain", providerKind: null },
      preview: "Default instructions",
    },
  ];
  if (text) {
    instructions.push({
      id: store.nextId("instructions"),
      key: PROFILE_INSTRUCTIONS_KEY,
      kind: { type: "instructions" },
      content: { blobRef: store.putText(text), mime: "text/plain", providerKind: null },
      preview: "Profile instructions",
    });
  }
  session.instructions = text;
  session.activeContext.entries = [...instructions, ...retained];
}

/// What `runAccepted` carries for a text submission.
export function inputSource(store: DemoStore, text: string, origin?: string): RunAcceptedSourceView {
  return {
    type: "input",
    entries: [{ origin, content: { blobRef: store.putText(text), mime: "text/plain", providerKind: null }, kind: { type: "message", role: "user" }, preview: text }],
  };
}

export function findRun(session: SessionRecord, runId: string): RunView | null {
  return session.runs.get(runId) ?? null;
}

export function activeRun(session: SessionRecord): RunView | null {
  return [...session.runs.values()].find(
    (run) => run.status === "running" || run.status === "cancelling" || run.status === "parked",
  ) ?? null;
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

export interface RunInput {
  text: string;
  /// Composer attachments, admitted as media entries before the text.
  media?: MessageAttachment[];
  origin?: string;
  submissionId?: string | null;
  /// Scripted turn; defaults to the session's or universe's responder.
  turn?: DemoTurn;
  source?: RunStartSource;
  /// Called once the run reaches a terminal state.
  onFinished?: (run: RunView) => void;
  /// Plays the first turn at once, without timers: for seeding a run that
  /// is already under way (or parked) when the demo opens.
  instant?: boolean;
}

type DemoRun = RunView & RunSummaryView;

/// Accepts a run: `running` at once when the session is idle, else `queued`
/// behind the active run (mirrors the hosted acceptance boundary).
export function startRun(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  input: RunInput,
): RunView {
  if (input.submissionId) {
    const existing = session.submissions.get(input.submissionId);
    if (existing) return existing;
  }
  const source = {
    type: "input" as const,
    items: input.source?.items ?? [
      ...(input.media ?? []).map((attachment) => ({ type: "media" as const, origin: input.origin, ...attachment })),
      ...(input.text.trim() ? [{ type: "text" as const, text: input.text, origin: input.origin }] : []),
    ],
    preview: input.text,
    previewTruncated: false,
  };
  const run: DemoRun = {
    id: store.nextId("run"),
    status: "queued",
    acceptedAtMs: Date.now(),
    source,
  };
  session.view.runs = [...(session.view.runs ?? []), run];
  session.runs.set(run.id, run);
  if (input.submissionId) session.submissions.set(input.submissionId, run);
  const joins: EventJoinsView = { runId: run.id, submissionId: input.submissionId ?? null };
  pushEvent(
    session,
    {
      type: "runAccepted",
      runId: run.id,
      submissionId: input.submissionId ?? null,
      source: inputSource(store, input.text, input.origin),
      requestedBy: requesterOf(input.origin),
    },
    joins,
  );

  const begin = () => {
    run.status = "running";
    run.startedAtMs = Date.now();
    session.view.activity = "working";
    pushEvent(session, { type: "runStarted", runId: run.id }, joins);
    session.turns += 1;
    if (session.view.engine === "external") {
      commitExternalEntries(
        session,
        inputEntries(store, input.text, input.media ?? [], { type: "runInput", inputIndex: 0, runId: run.id }, input.origin),
        joins,
      );
      const echoReply: Step = {
        delayMs: 500,
        apply: (at) => {
          const text = [input.text, ...session.steering.map(item => item.text)].join("\n");
          const reply = contextMessage(`${session.view.id}-${session.turns}-text`, "assistant", text,
            { type: "externalAgent", runId: run.id });
          reply.content = { ...reply.content, blobRef: store.putText(text) };
          commitExternalEntries(session, [reply], joins, at);
        },
      };
      schedule(session, run, [echoReply], () => {
        finishRun(session, run, "completed");
        input.onFinished?.(run);
      });
      return;
    }
    const entries = inputEntries(store, input.text, input.media ?? [], { type: "runInput", inputIndex: 0, runId: run.id }, input.origin);
    applyEntries(session, entries, joins);
    const respond = session.responder ?? universe.responder;
    const context = { store, universe, session, turn: session.turns };
    const turn =
      input.turn
      ?? store.debug?.(input.text, { ...context, run })
      ?? respond(responderText(input.text, input.media ?? []), context);
    playTurn(store, universe, session, run, turn, 1, input.onFinished, input.instant);
  };
  if (activeRun(session)) {
    session.queue.push({ runId: run.id, begin, input });
  } else {
    begin();
  }
  return run;
}

/// Why the model a message runs with refuses its media, in the runtime's
/// words, or null when it can be sent. Only a model whose input types the
/// model list reports refuses anything: unknown means the provider decides.
/// Text documents reach every model as text.
export function unsupportedInputRefusal(
  universe: UniverseState,
  model: ModelConfig | null,
  media: readonly MessageAttachment[],
): string | null {
  if (!model) return null;
  const listed = universe.models.models?.find((option) =>
    option.providerId === model.providerId && option.apiKind === model.apiKind && option.model === model.model);
  const inputTypes = listed?.inputTypes;
  if (!inputTypes) return null;
  const images = inputTypes.includes("image");
  const pdfs = inputTypes.includes("pdf");
  if (images && pdfs) return null;
  const refused = media.filter((attachment) =>
    (attachment.kind === "image" && !images) || (attachment.mime === "application/pdf" && !pdfs));
  if (!refused.length) return null;
  const limitation = !images && !pdfs ? "accepts text only" : images ? "does not accept PDFs" : "does not accept images";
  const mimes = [...new Set(refused.map((attachment) => attachment.mime))].join(", ");
  return refused.length === 1
    ? `${model.model} ${limitation}, so the attached ${mimes} cannot be sent`
    : `${model.model} ${limitation}, so the ${refused.length} attachments (${mimes}) cannot be sent`;
}

function requestGeneration(session: SessionRecord, run: RunView, turnId: string, at: number): void {
  const joins = { runId: run.id, turnId };
  pushEvent(session, { type: "turnStarted", runId: run.id, turnId }, joins, at);
  pushEvent(session, { type: "turnPlanned", runId: run.id, turnId }, joins, at);
  pushEvent(session, { type: "turnGenerationRequested", runId: run.id, turnId }, joins, at);
}

/// The provider rejected the request that first carried this input: the
/// turn ends rejected, the input leaves the active context, and the run
/// fails. The event log and the run record keep what was sent, and the
/// session goes on without it.
function rejectInput(
  session: SessionRecord,
  run: RunView,
  turnId: string,
  entryIds: string[],
  message: string,
  at: number,
): void {
  const joins = { runId: run.id, turnId };
  pushEvent(session, { type: "turnGenerationCompleted", runId: run.id, turnId, status: "rejected" }, joins, at);
  pushEvent(session, { type: "turnCompleted", turnId }, joins, at);
  removeEntries(session, entryIds, "inputRejected", joins, at);
  finishRun(session, run, "failed", at, { kind: "requestRejected", message, entryIds });
}

/// Consumes admitted steering as extra turns, then completes the run.
function afterTurns(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  run: RunView,
  turnIndex: number,
  onFinished?: (run: RunView) => void,
): void {
  const steer = session.steering.shift();
  if (steer === undefined) {
    finishRun(session, run, "completed");
    onFinished?.(run);
    return;
  }
  applyEntries(
    session,
    inputEntries(store, steer.text, steer.media ?? [], {
      type: "steering",
      inputIndex: 0,
      runId: run.id,
      steeringId: steer.steeringId,
    }, steer.origin),
    { runId: run.id },
  );
  const respond = session.responder ?? universe.responder;
  const context = { store, universe, session, turn: session.turns };
  const turn = store.debug?.(steer.text, { ...context, run })
    ?? respond(responderText(steer.text, steer.media ?? []), context);
  playTurn(store, universe, session, run, turn, turnIndex, onFinished);
}

/// Plays one turn of a run, then what it asks for: the next turn (steering)
/// or the end of the run, a failure, or a park on an approval. A question
/// that does not block is raised as the turn lands and the run goes on.
function playTurn(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  run: RunView,
  turn: DemoTurn,
  turnIndex: number,
  onFinished?: (run: RunView) => void,
  instant = false,
): void {
  const finished = (done: RunView) => {
    onFinished?.(done);
    turn.finished?.(done);
  };
  (instant ? playNow : schedule)(session, run, turnSteps(store, session, run, turn, turnIndex), () => {
    if (turn.question) askQuestion(store, session, run, turn.question);
    if (turn.fail) {
      finishRun(session, run, "failed", Date.now(), turn.fail);
      finished(run);
    } else if (turn.approval) {
      parkForApproval(store, universe, session, run, turn.approval, turnIndex + 1, finished);
    } else {
      afterTurns(store, universe, session, run, turnIndex + 1, finished);
    }
  });
}

/// Opens an interaction on its run and in the session's open list.
function openInteraction(session: SessionRecord, run: RunView, interaction: InteractionView, at: number): void {
  run.pendingInteractions = [...(run.pendingInteractions ?? []), interaction];
  session.view.pendingInteractions = [...(session.view.pendingInteractions ?? []), interaction];
  pushEvent(session, { type: "interactionRequested", runId: run.id, interaction }, { runId: run.id }, at);
}

/// Takes an interaction off its run and the session's open list.
function settleInteraction(session: SessionRecord, interaction: InteractionView): void {
  const others = (list?: InteractionView[]) => list?.filter((item) => item.interactionId !== interaction.interactionId);
  const run = findRun(session, interaction.runId);
  if (run) run.pendingInteractions = others(run.pendingInteractions);
  session.view.pendingInteractions = others(session.view.pendingInteractions);
}

/// Engine-shaped interaction ids (`interaction_3`).
function interactionId(store: DemoStore): string {
  return store.nextId("interaction").replace("-", "_");
}

/// Parks a run on one MCP tool call awaiting a decision; deciding it
/// (see respondInteractions) unparks the run with the turn the decision picks.
function parkForApproval(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  run: RunView,
  approval: NonNullable<DemoTurn["approval"]>,
  turnIndex: number,
  onFinished: (run: RunView) => void,
): void {
  const at = Date.now();
  const interaction: InteractionView = {
    interactionId: interactionId(store),
    runId: run.id,
    kind: "approval",
    blocking: true,
    requestedAtMs: at,
    subject: {
      kind: "mcpToolCall",
      serverId: approval.serverId,
      serverLabel: approval.serverLabel,
      toolName: approval.toolName,
      argumentsPreview: JSON.stringify(approval.arguments),
      argumentsRef: store.putText(JSON.stringify(approval.arguments, null, 2)),
    },
  };
  run.status = "parked";
  session.view.activity = "waiting";
  openInteraction(session, run, interaction, at);
  pushEvent(session, { type: "interactionRunParked", runId: run.id }, { runId: run.id }, at);
  session.parked ??= new Map();
  session.parked.set(run.id, (approved) => {
    session.parked?.delete(run.id);
    run.status = "running";
    session.view.activity = "working";
    pushEvent(session, { type: "interactionRunUnparked", runId: run.id }, { runId: run.id });
    playTurn(store, universe, session, run, approval.then(approved), turnIndex, onFinished);
  });
}

/// Raises a question that does not block: the run goes on and may end; the
/// question stays open until it is answered, dismissed, or the session closes.
function askQuestion(store: DemoStore, session: SessionRecord, run: RunView, question: NonNullable<DemoTurn["question"]>): void {
  const interaction: InteractionView = {
    interactionId: interactionId(store),
    runId: run.id,
    kind: "input",
    blocking: false,
    requestedAtMs: Date.now(),
    subject: { kind: "question", message: question.message },
    fields: question.fields,
  };
  openInteraction(session, run, interaction, interaction.requestedAtMs);
  if (question.answered) {
    session.questions ??= new Map();
    session.questions.set(interaction.interactionId, question.answered);
  }
}

/// How an answer reaches the session: the question quoted, then the answer.
function answerText(interaction: InteractionView, values: Record<string, InteractionValue>): string {
  const show = (value: InteractionValue | undefined) => Array.isArray(value) ? value.join(", ") : String(value ?? "");
  const fields = interaction.fields ?? [];
  const answer = fields.length === 1
    ? show(values[fields[0]!.id])
    : fields.filter((field) => field.id in values).map((field) => `${field.title ?? field.id}: ${show(values[field.id])}`).join("\n");
  const question = interaction.subject.kind === "question" ? interaction.subject.message : "";
  return `${question.split("\n").map((line) => `> ${line}`).join("\n")}\n\n${answer}`;
}

export type InteractionResponseResult =
  | { interactionId: string; status: "responded"; deliveredTo?: string }
  | { interactionId: string; status: "failed"; failure: { kind: string; message: string } };

/// `session/interactions/respond`: each response settles one open
/// interaction. A run parked on approvals goes on once none is left; an
/// accepted answer to a question steers the active run or starts one.
export function respondInteractions(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  responses: Array<{ interactionId: string; action: InteractionAction; values?: Record<string, InteractionValue>; note?: string }>,
  respondedBy?: Attribution,
): InteractionResponseResult[] {
  const declinedRuns = new Set<string>();
  const touchedRuns = new Set<string>();
  const results = responses.map(({ interactionId, action, values, note }): InteractionResponseResult => {
    const interaction = session.view.pendingInteractions?.find((item) => item.interactionId === interactionId);
    if (!interaction) {
      return { interactionId, status: "failed", failure: { kind: "unknown", message: "interaction was not found" } };
    }
    settleInteraction(session, interaction);
    pushEvent(session, {
      type: "interactionResponded", runId: interaction.runId, interactionId, action,
      ...(values ? { values } : {}), ...(note ? { note } : {}), ...(respondedBy ? { respondedBy } : {}),
    }, { runId: interaction.runId });
    if (interaction.blocking) {
      touchedRuns.add(interaction.runId);
      if (action !== "accept") declinedRuns.add(interaction.runId);
      return { interactionId, status: "responded" };
    }
    const answered = session.questions?.get(interactionId);
    session.questions?.delete(interactionId);
    if (action !== "accept") return { interactionId, status: "responded" };
    const text = answerText(interaction, values ?? {});
    // The input names the question it answers; the transcript shows the
    // answer on the question's row instead.
    const answerOrigin = `interaction:${interactionId}`;
    const active = activeRun(session);
    const steered = active ? steerRun(store, session, active.id, text, answerOrigin) : null;
    const run = steered?.run ?? startRun(store, universe, session, {
      text, origin: answerOrigin, ...(answered ? { turn: answered(values ?? {}) } : {}),
    });
    return { interactionId, status: "responded", deliveredTo: run.id };
  });
  for (const runId of touchedRuns) {
    const run = findRun(session, runId);
    if (!run || run.status !== "parked" || run.pendingInteractions?.some((item) => item.blocking)) continue;
    const resume = session.parked?.get(run.id);
    if (resume) resume(!declinedRuns.has(runId));
    else run.status = "running";
  }
  return results;
}

/// A blocking interaction ends with its run; a question stays open.
function expireBlockingInteractions(session: SessionRecord, run: RunView, at: number): void {
  for (const interaction of run.pendingInteractions?.filter((item) => item.blocking) ?? []) {
    settleInteraction(session, interaction);
    pushEvent(session, { type: "interactionExpired", runId: run.id, interactionId: interaction.interactionId }, { runId: run.id }, at);
  }
}

/// Why a demo run failed, with the context entries a rejection is about.
type DemoFailure = { kind: RunFailureKindView; message: string; entryIds?: string[] };

function failedEvent(runId: string, failure: DemoFailure) {
  return {
    type: "runFailed" as const, runId, kind: failure.kind, message: failure.message,
    ...(failure.entryIds?.length ? { entryIds: failure.entryIds } : {}),
  };
}

export function finishRun(
  session: SessionRecord,
  run: RunView,
  status: "completed" | "cancelled" | "failed",
  at = Date.now(),
  failure: DemoFailure = { kind: "internal", message: "demo run failed" },
): void {
  for (const timer of session.timers) clearTimeout(timer);
  session.timers.clear();
  session.pendingStep = undefined;
  session.hurryUntilMs = undefined;
  run.status = status;
  run.finishedAtMs = at;
  expireBlockingInteractions(session, run, at);
  session.parked?.delete(run.id);
  // Pending steering belongs only to the run that accepted it.
  session.steering.length = 0;
  const joins = { runId: run.id };
  if (status === "completed") {
    completeRunOutput(session, run, at);
  } else if (status === "cancelled") {
    pushEvent(session, { type: "runCancelled", runId: run.id }, joins, at);
  } else {
    run.failure = failure;
    pushEvent(session, failedEvent(run.id, failure), joins, at);
  }
  session.view.activity = "idle";
  const next = session.queue.shift();
  if (next) next.begin();
}

function completeRunOutput(session: SessionRecord, run: RunView, at: number): void {
  const message = run.entries?.slice().reverse().find(
    (entry) => entry.kind.type === "message" && entry.kind.role === "assistant",
  );
  run.output = message?.content;
  run.outputText = message?.text;
  pushEvent(session, { type: "runCompleted", runId: run.id, output: run.output ?? null }, { runId: run.id }, at);
}

/// `session/runs/cancel`: a queued run is cancelled outright; an active one
/// becomes `cancelling` and reaches `cancelled` on the tail shortly after.
export function cancelRun(session: SessionRecord, runId: string): RunView | null {
  const run = findRun(session, runId);
  if (!run) return null;
  if (run.status === "queued") {
    session.queue = session.queue.filter((queued) => queued.runId !== runId);
    run.status = "cancelled";
    run.finishedAtMs = Date.now();
    pushEvent(session, { type: "runCancelled", runId }, { runId });
    return run;
  }
  if (run.status !== "running") return run;
  for (const timer of session.timers) clearTimeout(timer);
  session.timers.clear();
  session.pendingStep = undefined;
  session.hurryUntilMs = undefined;
  run.status = "cancelling";
  pushEvent(session, { type: "runCancellationRequested", runId }, { runId });
  const timer = setTimeout(() => {
    session.timers.delete(timer);
    finishRun(session, run, "cancelled");
  }, 400);
  session.timers.add(timer);
  return run;
}

/// Validate both runs before consuming the queued input. The entire change
/// happens synchronously so a queued run cannot start between the two events.
export function steerQueuedRun(
  store: DemoStore, universe: UniverseState, session: SessionRecord, runId: string, queuedRunId: string,
) {
  const target = findRun(session, runId);
  if (!target) return null;
  const prior = session.queuedSteering.get(queuedRunId);
  if (prior) return prior.runId === runId ? { run: target, steeringId: prior.steeringId } : null;
  const queued = session.queue.find(entry => entry.runId === queuedRunId);
  if (!queued || findRun(session, queuedRunId)?.status !== "queued" || target.status !== "running") return null;
  const { text, origin, media = [] } = queued.input;
  if (origin === EVENT_ORIGIN || origin?.startsWith("interaction:") || (!text.trim() && !media.length)) return null;
  if (session.view.engine === "external") {
    if (!session.view.supportsSteering || media.length) return null;
  } else if (unsupportedInputRefusal(universe, modelOf(session.view.config), media)) return null;
  cancelRun(session, queuedRunId);
  const result = acceptSteering(store, session, target, text, origin, media,
    `internal:queued-steer:${queuedRunId}`, { kind: "actor", id: store.currentUser.id });
  session.queuedSteering.set(queuedRunId, { runId, steeringId: result.steeringId });
  return result;
}

/// `session/runs/steer`: admitted now, materializes at the next turn boundary.
export function steerRun(
  store: DemoStore,
  session: SessionRecord,
  runId: string,
  text: string,
  origin?: string,
  media: MessageAttachment[] = [],
  submissionId?: string,
): { steeringId: string; run: RunView } | null {
  const run = findRun(session, runId);
  if (!run || run.status !== "running") return null;
  if (session.view.engine === "external" && (!session.view.supportsSteering || media.length)) return null;
  return acceptSteering(store, session, run, text, origin, media, submissionId, requesterOf(origin));
}

function acceptSteering(
  store: DemoStore, session: SessionRecord, run: RunView, text: string, origin: string | undefined,
  media: MessageAttachment[], submissionId: string | undefined, requestedBy: Attribution | null,
) {
  const runId = run.id;
  const steeringId = store.nextId("steer");
  session.steering.push({ text, steeringId, origin, media });
  pushEvent(
    session,
    {
      type: "runSteeringAccepted",
      runId,
      steeringId,
      requestedBy,
      input: [
        ...media.map((attachment) => {
          const entry = contextMedia("", attachment, undefined, origin);
          return { origin, content: entry.content, kind: entry.kind, preview: entry.preview };
        }),
        ...(text.trim()
          ? [{ origin, content: { blobRef: store.putText(text), mime: "text/plain", providerKind: null }, kind: { type: "message" as const, role: "user" as const }, preview: text }]
          : []),
      ],
    },
    { runId, ...(submissionId ? { submissionId } : {}) },
  );
  if (session.view.engine === "external") {
    commitExternalEntries(session, inputEntries(store, text, media,
      { type: "steering", runId, steeringId, inputIndex: 0 }, origin), { runId });
  }
  return { steeringId, run };
}

/// `at` backdates the close for fixture history; live closes use the clock.
export function closeSession(session: SessionRecord, force: boolean, at = Date.now()): boolean {
  const active = activeRun(session);
  if (active && !force) return false;
  if (session.view.lifecycleStatus === "closed") return true;
  for (const queued of session.queue) {
    const run = findRun(session, queued.runId);
    if (run) {
      run.status = "cancelled";
      run.finishedAtMs = at;
    }
  }
  session.queue = [];
  if (active) finishRun(session, active, "cancelled", at);
  // Closing the session closes the questions still open in it.
  for (const interaction of session.view.pendingInteractions ?? []) {
    settleInteraction(session, interaction);
    session.questions?.delete(interaction.interactionId);
    pushEvent(session, { type: "interactionExpired", runId: interaction.runId, interactionId: interaction.interactionId }, { runId: interaction.runId }, at);
  }
  session.view.lifecycleStatus = "closed";
  session.view.activity = "idle";
  session.view.closedAtMs = at;
  if (session.view.retention.rootSessionId === session.view.id) {
    const duration = session.view.retention.deleteAfterCloseMs;
    session.view.retention.deleteAtMs = duration == null ? null : at + duration;
  }
  pushEvent(session, { type: "sessionClosed" } as SessionEventKindView, {}, at);
  return true;
}

// ---------------------------------------------------------------------------
// Turn choreography (shared by live runs and fixture history)
// ---------------------------------------------------------------------------

interface Step {
  delayMs: number;
  apply: (at: number) => void;
}

function toolCallEvents(store: DemoStore, tools: DemoToolCall[]): ToolCallEventView[] {
  return tools.map((tool) => {
    const callId = store.nextId("call");
    return {
      callId,
      toolId: tool.toolId,
      toolName: tool.name,
      argumentsRef: `blob:${callId}-args`,
      arguments: JSON.stringify(tool.arguments),
      display: tool.display,
    } as ToolCallEventView;
  });
}

/// One assistant turn as timed steps: (thinking + tool calls) → tool results
/// → reply. Tool-less turns collapse to a single generation.
function turnSteps(
  store: DemoStore,
  session: SessionRecord,
  run: RunView,
  turn: DemoTurn,
  index: number,
): Step[] {
  const runId = run.id;
  const tools = turn.tools ?? [];
  const steps: Step[] = [];
  let turnId = `${runId}-turn-${index}`;
  const joins = (extra: EventJoinsView = {}): EventJoinsView => ({ runId, turnId, ...extra });

  const openTurn = (at: number) => {
    pushEvent(session, { type: "turnStarted", runId, turnId }, joins(), at);
    pushEvent(session, { type: "turnPlanned", runId, turnId }, joins(), at);
    pushEvent(session, { type: "turnGenerationRequested", runId, turnId }, joins(), at);
  };
  // Token usage like a provider reports it, so run statistics have figures:
  // the active context plus a fixed instruction and tool overhead in, the
  // generation's own entries out, mostly cached after the first generation.
  let generation = 0;
  const closeGeneration = (at: number, output: ContextEntryView[]) => {
    generation += 1;
    const inputTokens = 4_800 + Math.ceil(entryChars(session.activeContext.entries) / 4);
    const cachedInputTokens = Math.round(inputTokens * (generation === 1 ? 0.71 : 0.94));
    const outputTokens = Math.max(40, Math.round(entryChars(output) / 4));
    pushEvent(
      session,
      {
        type: "turnGenerationCompleted",
        runId,
        turnId,
        status: "succeeded",
        usage: { inputTokens, cachedInputTokens, outputTokens },
      },
      joins(),
      at,
    );
    pushEvent(session, { type: "turnCompleted", turnId }, joins(), at);
  };

  steps.push({ delayMs: 0, apply: openTurn });

  if (tools.length > 0) {
    const calls = toolCallEvents(store, tools);
    const batchId = store.nextId("batch");
    steps.push({
      delayMs: turn.thinkMs ?? 700,
      apply: (at) => {
        const entries: ContextEntryView[] = [];
        if (turn.thinking) entries.push(contextReasoning(store.nextId("entry"), turn.thinking));
        for (const call of calls) {
          entries.push(contextToolCall(store.nextId("entry"), call.callId, call.toolName));
        }
        applyEntries(session, entries, joins(), at);
        closeGeneration(at, entries);
        pushEvent(
          session,
          { type: "toolBatchStarted", runId, turnId, batchId, calls },
          joins({ toolBatchId: batchId }),
          at,
        );
        for (const call of calls) {
          pushEvent(
            session,
            { type: "toolCallStarted", runId, turnId, batchId, callId: call.callId },
            joins({ toolBatchId: batchId, toolCallId: call.callId }),
            at,
          );
        }
      },
    });
    steps.push({
      delayMs: 1_100,
      apply: (at) => {
        const results: ContextEntryView[] = [];
        calls.forEach((call, i) => {
          const tool = tools[i]!;
          pushEvent(
            session,
            {
              type: "toolCallCompleted",
              runId,
              turnId,
              batchId,
              callId: call.callId,
              status: tool.isError ? "failed" : "succeeded",
            },
            joins({ toolBatchId: batchId, toolCallId: call.callId }),
            at,
          );
          results.push(
            contextToolResult(store.nextId("entry"), call.callId, tool.output, tool.isError ?? false),
          );
        });
        applyEntries(session, results, joins({ toolBatchId: batchId }), at);
        pushEvent(
          session,
          { type: "toolBatchCompleted", runId, turnId, batchId },
          joins({ toolBatchId: batchId }),
          at,
        );
        turnId = `${runId}-turn-${index}b`;
        openTurn(at);
      },
    });
  }

  steps.push({
    delayMs: tools.length > 0 ? 900 : turn.thinkMs ?? (turn.thinking ? 1_200 : 800),
    apply: (at) => {
      const entries: ContextEntryView[] = [];
      if (turn.thinking && tools.length === 0) {
        entries.push(contextReasoning(store.nextId("entry"), turn.thinking));
      }
      if (turn.text) {
        entries.push(contextMessage(store.nextId("entry"), "assistant", turn.text,
          turn.external ? { type: "externalAgent", runId } : undefined));
      }
      applyEntries(session, entries, joins(), at);
      closeGeneration(at, entries);
      turn.landed?.(at);
    },
  });
  return steps;
}

function schedule(session: SessionRecord, run: RunView, steps: Step[], done: () => void): void {
  let index = 0;
  const next = () => {
    if (run.status !== "running") return;
    const step = steps[index++];
    if (!step) {
      done();
      return;
    }
    const arm = (requestedMs: number) => {
      const delayMs = session.hurryUntilMs === undefined
        ? requestedMs
        : Math.min(requestedMs, Math.max(0, session.hurryUntilMs - Date.now()));
      const timer = setTimeout(() => {
        session.timers.delete(timer);
        if (session.pendingStep?.timer === timer) session.pendingStep = undefined;
        if (run.status !== "running") return;
        step.apply(Date.now());
        next();
      }, delayMs);
      session.timers.add(timer);
      session.pendingStep = { timer, dueAtMs: Date.now() + delayMs, rearm: arm };
    };
    arm(step.delayMs);
  };
  next();
}

/// Applies every step at once, then what follows them.
function playNow(_session: SessionRecord, run: RunView, steps: Step[], done: () => void): void {
  const at = Date.now();
  for (const step of steps) {
    if (run.status !== "running") return;
    step.apply(at);
  }
  done();
}

/// Makes the active run land within `withinMs`, as a model answering
/// sooner would: its pending step and every one after it are due by then.
/// Steps due sooner keep their time; an earlier deadline is kept.
export function hurryRun(session: SessionRecord, withinMs: number): void {
  if (!activeRun(session)) return;
  const deadline = Date.now() + withinMs;
  if (session.hurryUntilMs !== undefined && session.hurryUntilMs <= deadline) return;
  session.hurryUntilMs = deadline;
  const pending = session.pendingStep;
  if (!pending || pending.dueAtMs <= deadline) return;
  clearTimeout(pending.timer);
  session.timers.delete(pending.timer);
  pending.rearm(withinMs);
}

// ---------------------------------------------------------------------------
// Fixture history
// ---------------------------------------------------------------------------

export interface Exchange {
  /// When the user message arrived (ms since epoch).
  at: number;
  user: string;
  turn: DemoTurn;
  /// The member who sent it; the demo user by default.
  by?: string;
}

/// Appends a completed run to a session's history without timers, spacing
/// the events a few seconds apart so timestamps look lived-in.
export function appendExchange(
  store: DemoStore,
  universe: UniverseState,
  session: SessionRecord,
  exchange: Exchange,
): RunView {
  const run: DemoRun = {
    id: store.nextId("run"),
    status: "running",
    acceptedAtMs: exchange.at,
    source: {
      type: "input",
      items: [{ type: "text", text: exchange.user }],
      preview: exchange.user,
      previewTruncated: false,
    },
    startedAtMs: exchange.at,
  };
  session.view.runs = [...(session.view.runs ?? []), run];
  session.runs.set(run.id, run);
  const joins = { runId: run.id };
  let at = exchange.at;
  const origin = inputOrigin(exchange.user);
  pushEvent(session, {
    type: "runAccepted", runId: run.id, source: inputSource(store, exchange.user, origin),
    requestedBy: historyRequester(store, origin, exchange.by),
  }, joins, at);
  pushEvent(session, { type: "runStarted", runId: run.id }, joins, at);
  session.turns += 1;
  applyEntries(
    session,
    [
      contextMessage(store.nextId("entry"), "user", exchange.user, {
        type: "runInput",
        inputIndex: 0,
        runId: run.id,
      }, origin),
    ],
    joins,
    at,
  );
  for (const step of turnSteps(store, session, run, exchange.turn, 1)) {
    at += step.delayMs * 4;
    step.apply(at);
  }
  finishRun(session, run, "completed", at + 500);
  void universe;
  return run;
}

/// One generation of a scripted run: optional thinking, optional tool
/// batch, and the reply — which an intermediate step leaves out so the run
/// continues into the next generation.
export interface ScriptedStep {
  /// Standalone runs before this step; triggered runs inside its first generation.
  compaction?: { mode: "standalone" | "providerTriggered"; summary: string };
  thinking?: string;
  tools?: DemoToolCall[];
  text?: string;
}

export interface ScriptedRun {
  /// When the user message arrived (ms since epoch).
  at: number;
  user: string;
  steps: ScriptedStep[];
  /// The member who sent it; the demo user by default.
  by?: string;
  /// Steering admitted after the 1-based step; it lands before the next one.
  steer?: { afterStep: number; text: string };
  /// The run fails after its last step with this message, or as this kind;
  /// `aboutLastTools` attributes it to the last step's tool results.
  failure?: string | { kind: RunFailureKindView; message: string; aboutLastTools?: boolean };
}

function entryChars(entries: ContextEntryView[]): number {
  return entries.reduce((sum, entry) => sum + (entry.text?.length ?? entry.preview?.length ?? 0), 0);
}

/// Reflect seeded compaction policy and observations in the settings view.
export function refreshDemoCompactionView(session: SessionRecord, observedTokens: number | null = null): void {
  const context = session.view.config?.context as {
    inputLimitTokens?: number;
    compaction?: { mode?: string; compactThresholdTokens?: number };
  } | undefined;
  if (!context && !session.view.activeContext?.compaction) return;
  const policy = context?.compaction;
  // The session's mode, else the model's catalog default, else standalone.
  const listed = session.listedModel?.();
  const modelMode = listed?.defaults?.compaction?.mode;
  const modeSource = policy?.mode ? "session" : modelMode ? "model" : "engine";
  const mode = policy?.mode ?? modelMode;
  const requestedMode = mode === "disabled" ? "disabled" : mode === "providerTriggered" ? "providerTriggered" : "providerStandalone";
  // Every run knows its model's input limit when the catalog does.
  const inputLimitTokens = context?.inputLimitTokens ?? listed?.capabilities.maxInputTokens ?? null;
  const compactThresholdTokens = requestedMode === "disabled" ? null : policy?.compactThresholdTokens
    ?? (requestedMode === "providerStandalone" && inputLimitTokens ? Math.floor(inputLimitTokens * 0.8) : null);
  session.view.activeContext = {
    compaction: {
      requestedMode, modeSource, effectiveMode: requestedMode,
      effectiveStrategy: requestedMode === "disabled" ? "disabled" : requestedMode === "providerTriggered" ? "providerTriggered"
        : modelOf(session.view.config)?.apiKind === "openai:completions" ? "modelSummary" : "nativePreferred",
      inputLimitTokens, compactThresholdTokens, observedTokens,
      thresholdSource: requestedMode === "disabled" ? "disabled" : policy?.compactThresholdTokens != null ? "override"
        : requestedMode === "providerTriggered" ? "providerDefault" : inputLimitTokens ? "inputCapacity" : "contextLengthError",
      pending: false, queued: false, recoveryAttempts: 0,
    },
  };
}

function nativeCompactionEntry(store: DemoStore, session: SessionRecord, summary: string, source: ContextEntrySourceView): ContextEntryView {
  const apiKind = modelOf(session.view.config)?.apiKind;
  if (apiKind !== "openai:responses" && apiKind !== "anthropic:messages") {
    throw new Error("Native demo compaction requires Responses or Messages");
  }
  const providerKind = apiKind === "openai:responses"
    ? "openai.responses.compaction" : "anthropic.messages.compaction";
  // The opaque artifact is simulated; the fixture's facts stay available in CAS.
  const payload = JSON.stringify({ type: "compaction", content: summary, signature: "demo-compaction-signature" });
  return {
    id: store.nextId("compaction"), kind: { type: "providerOpaque" }, source,
    content: { blobRef: store.putText(payload), mime: "application/json", providerKind },
    preview: "Native compaction state",
  };
}

function removeCompactedEntries(session: SessionRecord, entryIds: string[], joins: EventJoinsView, at: number): void {
  removeEntries(session, entryIds, "providerCompacted", joins, at);
}

/// Takes entries out of the active context and records why.
function removeEntries(
  session: SessionRecord,
  entryIds: string[],
  reason: ContextRemovalReason,
  joins: EventJoinsView,
  at: number,
): void {
  const covered = new Set(entryIds);
  const baseRevision = session.activeContext.revision++;
  session.activeContext.entries = session.activeContext.entries.filter((entry) => !covered.has(entry.id));
  refreshDemoCompactionView(session);
  pushEvent(session, {
    type: "contextEntriesRemoved", baseRevision, revision: session.activeContext.revision,
    entryIds, reason,
  }, joins, at);
}

function appendStandaloneCompaction(store: DemoStore, session: SessionRecord, runId: string, summary: string, at: number): void {
  const eligible = session.activeContext.entries.filter((entry) => entry.kind.type !== "instructions" && entry.kind.type !== "catalog");
  const turns = [...new Set(eligible.flatMap((entry) => entry.source && "turnId" in entry.source ? [entry.source.turnId] : []))];
  const retained = new Set(turns.slice(-2));
  const cut = eligible.findIndex((entry) => entry.source && "turnId" in entry.source && retained.has(entry.source.turnId));
  if (cut <= 0) throw new Error("Standalone demo compaction needs older context and two completed tail turns");
  const covered = eligible.slice(0, cut);
  const joins = { runId };
  const baseRevision = session.activeContext.revision++;
  pushEvent(session, {
    type: "contextCompactionRequested", baseRevision, revision: session.activeContext.revision,
    trigger: "highWatermark",
  }, joins, at);
  removeCompactedEntries(session, covered.map((entry) => entry.id), joins, at + 2_000);
  applyEntries(session, [nativeCompactionEntry(store, session, summary,
    { type: "runtime", label: "standalone_compaction_prefix" })], joins, at + 2_000);
  const usage: LlmUsageView = {
    inputTokens: Math.max(1_600, Math.ceil(entryChars(covered) / 4)), outputTokens: 180, cachedInputTokens: 0,
  };
  const finishedBase = session.activeContext.revision++;
  pushEvent(session, {
    type: "contextCompactionFinished", baseRevision: finishedBase, revision: session.activeContext.revision,
    status: "succeeded", usage, calls: 1,
  }, joins, at + 2_000);
  refreshDemoCompactionView(session);
}

/// Appends a finished run written step by step, where `appendExchange`'s
/// single turn is not enough: several generations, a tool batch per
/// generation, steering admitted mid-run, a failed run, and token usage on
/// every `turnGenerationCompleted`. Timestamps advance a few seconds per
/// step from `script.at`.
export function appendScriptedRun(store: DemoStore, session: SessionRecord, script: ScriptedRun): RunView {
  const run: DemoRun = {
    id: store.nextId("run"),
    status: "running",
    acceptedAtMs: script.at,
    source: {
      type: "input",
      items: [{ type: "text", text: script.user }],
      preview: script.user,
      previewTruncated: false,
    },
    startedAtMs: script.at,
  };
  session.view.runs = [...(session.view.runs ?? []), run];
  session.runs.set(run.id, run);
  const runJoins: EventJoinsView = { runId: run.id };
  let clock = script.at;
  const origin = inputOrigin(script.user);
  pushEvent(session, {
    type: "runAccepted", runId: run.id, source: inputSource(store, script.user, origin),
    requestedBy: historyRequester(store, origin, script.by),
  }, runJoins, clock);
  pushEvent(session, { type: "runStarted", runId: run.id }, runJoins, clock);
  session.turns += 1;
  applyEntries(
    session,
    [
      contextMessage(store.nextId("entry"), "user", script.user, {
        type: "runInput",
        inputIndex: 0,
        runId: run.id,
      }, origin),
    ],
    runJoins,
    clock,
  );

  let generation = 0;
  let compacted = session.activeContext.entries.some((entry) => entry.kind.type === "providerOpaque"
    && entry.content?.providerKind?.endsWith(".compaction"));
  const generate = (turnId: string, joins: EventJoinsView, entries: ContextEntryView[], thinkMs: number, triggeredSummary?: string) => {
    generation += 1;
    pushEvent(session, { type: "turnStarted", runId: run.id, turnId }, joins, clock);
    pushEvent(session, { type: "turnPlanned", runId: run.id, turnId }, joins, clock);
    pushEvent(session, { type: "turnGenerationRequested", runId: run.id, turnId }, joins, clock);
    clock += thinkMs;
    const covered = triggeredSummary ? session.activeContext.entries.filter((entry) => entry.kind.type !== "instructions" && entry.kind.type !== "catalog").map((entry) => entry.id) : [];
    if (triggeredSummary) entries = [nativeCompactionEntry(store, session, triggeredSummary,
      { type: "assistantOutput", runId: run.id, turnId }), ...entries];
    const ordinaryInput = compacted ? 2_000 + Math.ceil(entryChars(session.activeContext.entries) / 4)
      : 5_200 + 640 * generation + 900 * session.turns;
    const inputTokens = triggeredSummary ? Math.max(ordinaryInput, (session.view.activeContext?.compaction?.compactThresholdTokens ?? 50_000) + 2_000) : ordinaryInput;
    applyEntries(session, entries, joins, clock);
    const cachedInputTokens = Math.round(inputTokens * (generation === 1 ? 0.71 : 0.94));
    const outputTokens = Math.max(40, Math.round(entryChars(entries) / 4));
    pushEvent(
      session,
      {
        type: "turnGenerationCompleted",
        runId: run.id,
        turnId,
        status: "succeeded",
        usage: { inputTokens, cachedInputTokens, outputTokens },
      },
      joins,
      clock,
    );
    pushEvent(session, { type: "turnCompleted", turnId }, joins, clock);
    refreshDemoCompactionView(session, inputTokens + outputTokens);
    if (triggeredSummary) {
      removeCompactedEntries(session, covered, joins, clock);
      compacted = true;
    }
  };

  let turn = 0;
  let lastToolResults: string[] = [];
  script.steps.forEach((step, index) => {
    const tools = step.tools ?? [];
    if (step.compaction?.mode === "standalone") {
      clock += 700;
      appendStandaloneCompaction(store, session, run.id, step.compaction.summary, clock);
      clock += 2_000;
      compacted = true;
    }
    const triggeredSummary = step.compaction?.mode === "providerTriggered" ? step.compaction.summary : undefined;
    turn += 1;
    let turnId = `${run.id}-turn-${turn}`;
    const joins = (extra: EventJoinsView = {}): EventJoinsView => ({ runId: run.id, turnId, ...extra });
    clock += 1_500;
    if (tools.length > 0) {
      const calls = toolCallEvents(store, tools);
      const requested: ContextEntryView[] = [];
      if (step.thinking) requested.push(contextReasoning(store.nextId("entry"), step.thinking));
      for (const call of calls) {
        requested.push(contextToolCall(store.nextId("entry"), call.callId, call.toolName));
      }
      generate(turnId, joins(), requested, step.thinking ? 4_000 : 2_200, triggeredSummary);
      const batchId = store.nextId("batch");
      pushEvent(
        session,
        { type: "toolBatchStarted", runId: run.id, turnId, batchId, calls },
        joins({ toolBatchId: batchId }),
        clock,
      );
      for (const call of calls) {
        pushEvent(
          session,
          { type: "toolCallStarted", runId: run.id, turnId, batchId, callId: call.callId },
          joins({ toolBatchId: batchId, toolCallId: call.callId }),
          clock,
        );
      }
      clock += 900 + 600 * calls.length;
      const results: ContextEntryView[] = [];
      calls.forEach((call, i) => {
        const tool = tools[i];
        if (!tool) return;
        pushEvent(
          session,
          {
            type: "toolCallCompleted",
            runId: run.id,
            turnId,
            batchId,
            callId: call.callId,
            status: tool.isError ? "failed" : "succeeded",
          },
          joins({ toolBatchId: batchId, toolCallId: call.callId }),
          clock,
        );
        results.push(contextToolResult(store.nextId("entry"), call.callId, tool.output, tool.isError ?? false));
      });
      applyEntries(session, results, joins({ toolBatchId: batchId }), clock);
      lastToolResults = results.map((entry) => entry.id);
      pushEvent(
        session,
        { type: "toolBatchCompleted", runId: run.id, turnId, batchId },
        joins({ toolBatchId: batchId }),
        clock,
      );
      if (step.text) {
        turn += 1;
        turnId = `${run.id}-turn-${turn}`;
        clock += 1_200;
        generate(turnId, joins(), [contextMessage(store.nextId("entry"), "assistant", step.text)], 2_600);
      }
    } else {
      const entries: ContextEntryView[] = [];
      if (step.thinking) entries.push(contextReasoning(store.nextId("entry"), step.thinking));
      entries.push(contextMessage(store.nextId("entry"), "assistant", step.text ?? ""));
      generate(turnId, joins(), entries, step.thinking ? 5_000 : 2_400, triggeredSummary);
    }
    if (script.steer && script.steer.afterStep === index + 1) {
      const steeringId = store.nextId("steer");
      const text = script.steer.text;
      const steerOrigin = inputOrigin(text);
      clock += 700;
      pushEvent(
        session,
        {
          type: "runSteeringAccepted",
          runId: run.id,
          steeringId,
          requestedBy: historyRequester(store, steerOrigin, script.by),
          input: [{ origin: steerOrigin, content: { blobRef: store.putText(text), mime: "text/plain", providerKind: null }, kind: { type: "message", role: "user" }, preview: text }],
        },
        runJoins,
        clock,
      );
      clock += 300;
      applyEntries(
        session,
        [
          {
            ...contextMessage(store.nextId("entry"), "user", text, undefined, steerOrigin),
            source: { type: "steering", runId: run.id, steeringId, inputIndex: 0 },
          },
        ],
        runJoins,
        clock,
      );
    }
  });

  clock += 400;
  run.finishedAtMs = clock;
  if (script.failure) {
    const { aboutLastTools, ...failure } = typeof script.failure === "string"
      ? { kind: "internal" as const, message: script.failure } : script.failure;
    run.status = "failed";
    run.failure = aboutLastTools ? { ...failure, entryIds: lastToolResults } : failure;
    pushEvent(session, failedEvent(run.id, run.failure), runJoins, clock);
  } else {
    run.status = "completed";
    completeRunOutput(session, run, clock);
  }
  return run;
}

export interface RejectedRun {
  /// When the user message arrived (ms since epoch).
  at: number;
  user: string;
  /// Attachments sent with it, admitted before the text.
  media?: MessageAttachment[];
  /// The provider's rejection, or Lightspeed's own when it refuses to send.
  message: string;
  /// The member who sent it; the demo user by default.
  by?: string;
}

/// Appends a run whose first request was rejected, as history: the input
/// is applied, the turn ends rejected, the input is withdrawn from the
/// active context, and the run fails as `requestRejected`.
export function appendRejectedRun(store: DemoStore, session: SessionRecord, script: RejectedRun): RunView {
  const media = script.media ?? [];
  const origin = inputOrigin(script.user);
  const run: DemoRun = {
    id: store.nextId("run"),
    status: "running",
    acceptedAtMs: script.at,
    source: {
      type: "input",
      items: [
        ...media.map((attachment) => ({ type: "media" as const, ...attachment })),
        ...(script.user.trim() ? [{ type: "text" as const, text: script.user }] : []),
      ],
      preview: script.user,
      previewTruncated: false,
    },
    startedAtMs: script.at,
  };
  session.view.runs = [...(session.view.runs ?? []), run];
  session.runs.set(run.id, run);
  const joins: EventJoinsView = { runId: run.id };
  pushEvent(session, {
    type: "runAccepted", runId: run.id, source: inputSource(store, script.user, origin),
    requestedBy: historyRequester(store, origin, script.by),
  }, joins, script.at);
  pushEvent(session, { type: "runStarted", runId: run.id }, joins, script.at);
  session.turns += 1;
  const entries = inputEntries(store, script.user, media, { type: "runInput", inputIndex: 0, runId: run.id }, origin);
  applyEntries(session, entries, joins, script.at);
  const turnId = `${run.id}-turn-1`;
  requestGeneration(session, run, turnId, script.at + 300);
  rejectInput(session, run, turnId, entries.map((entry) => entry.id), script.message, script.at + 900);
  return run;
}

/// Plain back-and-forth without runs (chat-style history where the
/// transport, not the engine, is the interesting part).
export function appendMessages(
  store: DemoStore,
  session: SessionRecord,
  messages: Array<{ at: number; role: ContextMessageRoleView; text: string }>,
): void {
  for (const message of messages) {
    applyEntries(session, [contextMessage(store.nextId("entry"), message.role, message.text)], {}, message.at);
  }
}
