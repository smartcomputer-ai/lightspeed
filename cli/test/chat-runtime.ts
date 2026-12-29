import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import type { ContextEntryView, InteractionView, ModelListResponse, SessionDraftChange, SessionEventKindView, SessionEventView, SessionSummaryView } from "@lightspeed-ai/sdk";
import { HTTP_CONTRACT_REVISION, HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";

type Json = Record<string, unknown>;
/** `chosen` is what somebody gave the session, as `session/read` returns it. */
interface Stored { chosen: Json; events: SessionEventView[]; streams: Set<ServerResponse>; activeConfig?: Json; open: InteractionView[]; closed: boolean; displayName?: string }
export interface Call { operation: string; params: Json }

const ROUTES = Object.entries(HTTP_OPERATIONS).map(([operation, { method, path }]) => ({
  operation, method, pattern: new RegExp(`^${path.replace(/\{([^}]+)\}/g, (_, name: string) => `(?<${name}>[^/]+)`)}$`),
}));

/** A runtime with one universe that speaks the real HTTP API and event stream. Tests decide what its agent does. */
export class ChatRuntime {
  readonly calls: Call[] = [];
  readonly sessions = new Map<string, Stored>();
  models: ModelListResponse = { models: [], providers: [], apiKinds: [] };
  /** Called for each accepted run. By default nothing happens until the test says so. */
  onRun: (run: { sessionId: string; runId: string; text: string }) => void = () => {};
  /** Answer an operation differently, for example with a failure. */
  override: (call: Call) => { status: number; body: unknown } | undefined = () => undefined;
  private runs = 0;
  private items = 0;
  private readonly server = createServer((request, response) => void this.handle(request, response));

  async start(): Promise<string> {
    await new Promise<void>(resolve => this.server.listen(0, "127.0.0.1", resolve));
    return `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
  }

  async stop(): Promise<void> {
    this.server.closeAllConnections();
    await new Promise(resolve => this.server.close(resolve));
  }

  session(id: string): Stored {
    const session = this.sessions.get(id);
    if (!session) throw new Error(`no session ${id}`);
    return session;
  }

  create(id: string, chosen: Json = {}): Stored {
    const activeConfig = { model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-test" } };
    const session: Stored = { chosen: { configRevision: 1, ...chosen }, events: [], streams: new Set(), ...(chosen.external ? {} : { activeConfig }), open: [], closed: false };
    this.sessions.set(id, session);
    return session;
  }

  /** Commit events and change live drafts in one frame, as the runtime does. */
  emit(id: string, kinds: SessionEventKindView[], drafts: SessionDraftChange[] = [], joins: Json = {}): void {
    const session = this.session(id);
    const events = kinds.map((kind, index) => ({ sessionId: id, cursor: { seq: session.events.length + index + 1 }, observedAtMs: Date.now(), joins, kind }) as SessionEventView);
    session.events.push(...events);
    for (const { kind } of events) {
      if (kind.type === "interactionRequested") session.open.push(kind.interaction);
      if (kind.type === "interactionResponded") session.open = session.open.filter(({ interactionId }) => interactionId !== kind.interactionId);
      if (kind.type === "sessionClosed") session.closed = true;
    }
    for (const stream of session.streams) frame(stream, "session/follow/update", { events, through: { seq: session.events.length }, drafts });
  }

  item(entry: Partial<ContextEntryView> & Pick<ContextEntryView, "kind">): ContextEntryView {
    const id = `item_${++this.items}`;
    return { id, content: { blobRef: `sha256:${id}` }, ...entry } as ContextEntryView;
  }

  /** The usual start of a run: accepted, started, and its input in the conversation. */
  begin(id: string, runId: string, text: string): void {
    this.emit(id, [
      { type: "runStarted", runId } as SessionEventKindView,
      { type: "contextEntriesApplied", entries: [this.item({ kind: { type: "message", role: "user" }, text, source: { type: "runInput", runId, inputIndex: 0 } })] } as unknown as SessionEventKindView,
      { type: "turnStarted", runId, turnId: "turn_1" } as SessionEventKindView,
    ]);
  }

  draft(id: string, runId: string, text: string, itemId = "draft_1"): void {
    this.emit(id, [], [{ type: "put", item: { kind: "assistant", generation: "g", itemId, runId, turnId: "turn_1", text } }]);
  }

  /** The assistant's message, which also ends its draft. Returns its content reference. */
  say(id: string, runId: string, text: string, draft?: string): string {
    const item = this.item({ kind: { type: "message", role: "assistant" }, text, source: { type: "assistantOutput", runId, turnId: "turn_1" } });
    this.emit(id, [
      { type: "contextEntriesApplied", entries: [item] } as unknown as SessionEventKindView,
    ], draft ? [{ type: "remove", generation: "g", itemId: draft, runId, turnId: "turn_1" } as SessionDraftChange] : []);
    return item.content.blobRef;
  }

  /** What the runtime tells the model about its commands. */
  note(id: string, text: string): void {
    this.emit(id, [{ type: "contextEntriesApplied", entries: [this.item({
      kind: { type: "message", role: "user" }, text, origin: "runtime.running_commands", source: { type: "runtime", label: "running_commands" },
    })] } as unknown as SessionEventKindView]);
  }

  end(id: string, runId: string, kind: Json = { type: "runCompleted" }): void {
    this.emit(id, [{ runId, ...kind } as unknown as SessionEventKindView]);
  }

  private async handle(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const url = new URL(request.url!, "http://runtime");
    const route = ROUTES.map(({ operation, method, pattern }) => ({ operation, match: method === request.method ? pattern.exec(url.pathname) : null })).find(({ match }) => match);
    if (!route) return reply(response, 404, problem(404, "notFound", url.pathname));
    let text = "";
    for await (const chunk of request) text += chunk;
    const path = Object.fromEntries(Object.entries(route.match!.groups ?? {}).map(([name, value]) => [name, decodeURIComponent(value)]));
    const params = { ...path, ...Object.fromEntries(url.searchParams), ...(text ? JSON.parse(text) as Json : {}) };
    const call = { operation: route.operation, params };
    this.calls.push(call);
    const other = this.override(call);
    if (other) return reply(response, other.status, other.body);
    const result = this.answer(call, response);
    if (result !== undefined) reply(response, 200, result);
  }

  private answer({ operation, params }: Call, response: ServerResponse): unknown {
    const id = String(params.sessionId ?? params.session_id ?? "");
    switch (operation) {
      case "initialize":
        return { runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, serverInfo: { name: "test", version: "0" }, caller: { single: true }, defaultUniverse: "development" };
      case "deployment/universes/read": return { universe: { universeId: "11111111-1111-4111-8111-111111111111", handle: "development" } };
      case "session/start": case "session/external/start":
        if (this.sessions.has(id)) { reply(response, 409, problem(409, "conflict", "session exists")); return undefined; }
        this.create(id, operation === "session/start" ? { profile: params.profile, config: params.config } : { external: { agentId: params.agentId, environmentId: params.environmentId, directory: params.directory, options: {} } });
        return { session: { id, lifecycleStatus: "new", activity: "idle", configRevision: 1, contextRevision: 1 } };
      case "session/list": return { sessions: [...this.sessions].map(([key, session], index) => summary(key, session, index)) };
      case "models/list": return this.models;
      case "session/skills/list": return { catalogs: [] };
      case "session/config/put": this.session(id).chosen = { configRevision: 2, configStatus: { pending: true }, config: params.config }; return { session: { id, configRevision: 2 } };
    }
    const session = this.sessions.get(id);
    if (!session) { reply(response, 404, problem(404, "notFound", `session ${id} not found`)); return undefined; }
    switch (operation) {
      case "session/read": return { session: { ...summary(id, session, 0), ...session.chosen, activeConfig: session.activeConfig, activeContext: { revision: 1 }, pendingInteractions: session.open, runs: [] } };
      case "session/events/read": {
        const end = params.before ? cursor(params.before) - 1 : session.events.length;
        const limit = Number(params.limit ?? 100);
        const events = params.direction === "backward" ? session.events.slice(Math.max(0, end - limit), end) : session.events.slice(cursor(params.after), cursor(params.after) + limit);
        const complete = params.direction !== "backward" || end - limit <= 0;
        return { events, complete, headCursor: { seq: session.events.length }, ...(complete ? {} : { nextCursor: { seq: end - limit + 1 } }) };
      }
      case "session/events/follow": {
        response.writeHead(200, { "content-type": "text/event-stream" });
        response.flushHeaders();
        const after = cursor(params.after);
        if (session.events.length > after) frame(response, "session/follow/update", { events: session.events.slice(after), through: { seq: session.events.length }, drafts: [] });
        session.streams.add(response);
        response.on("close", () => session.streams.delete(response));
        return undefined;
      }
      case "session/runs/start": {
        const runId = `run_${++this.runs}`;
        const source = params.source as { items: { text: string }[] };
        this.emit(id, [{ type: "runAccepted", runId, submissionId: params.submissionId, input: [], source: {} } as unknown as SessionEventKindView]);
        setImmediate(() => this.onRun({ sessionId: id, runId, text: source.items.map(item => item.text).join("\n") }));
        return { run: { id: runId, status: "queued", acceptedAtMs: Date.now(), source } };
      }
      case "session/runs/steer": return { steeringId: "steering_1" };
      case "session/runs/cancel":
        this.emit(id, [{ type: "runCancellationRequested", runId: params.runId } as SessionEventKindView]);
        return { run: { id: params.runId, status: "cancelling", acceptedAtMs: 0, source: {} } };
      case "session/interactions/respond": {
        const [given] = params.responses as { interactionId: string; action: string; values?: Json; note?: string }[];
        const interaction = session.open.find(({ interactionId }) => interactionId === given!.interactionId)!;
        this.emit(id, [{ type: "interactionResponded", runId: interaction.runId, ...given } as unknown as SessionEventKindView]);
        return { results: [{ interactionId: given!.interactionId, status: "applied" }] };
      }
    }
    reply(response, 501, problem(501, "internal", operation));
    return undefined;
  }
}

function summary(id: string, session: Stored, index: number): Partial<SessionSummaryView> {
  return { id, lifecycleStatus: session.closed ? "closed" : "open", activity: "idle", createdAtMs: 0, updatedAtMs: Date.now() - index * 3_600_000, ...(session.displayName ? { displayName: session.displayName } : {}) };
}

/** Cursors travel as `7`, `{"seq":7}` or an object, depending on where the API puts them. */
function cursor(value: unknown): number {
  const read = typeof value === "string" ? JSON.parse(value) as unknown : value;
  return typeof read === "object" && read !== null ? Number((read as { seq: number }).seq) : Number(read ?? 0);
}

const problem = (status: number, kind: string, detail: string) => ({ type: "about:blank", title: kind, status, kind, detail });
const frame = (response: ServerResponse, event: string, data: unknown) => response.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
function reply(response: ServerResponse, status: number, body: unknown): void {
  response.writeHead(status, { "content-type": status < 400 ? "application/json" : "application/problem+json" });
  response.end(JSON.stringify(body));
}
