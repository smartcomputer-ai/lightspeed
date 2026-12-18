import { defaultEnvironmentAttachment, environmentAttachments, isEnvironmentAttached } from "@/lib/sessions/resource-features";
import { demoUniverseActions } from "../access";
import { controlledSessionBotId } from "@/lib/sessions/lifecycle-controller";
import { modelFromConfig } from "@/lib/model-defaults";
/// Session routes over the engine simulation: the sessions browser, the
/// transcript's long-poll tail, run control, and the settings sheet. Shapes
/// and status codes follow the platform backend's gateway so the UI cannot
/// tell the difference.
import { Hono, type Context } from "hono";
import {
  MAX_ATTACHMENT_BYTES,
  attachmentUploadSchema,
  canCloseSession,
  canDeleteSession,
  canRenameSession,
  externalSessionEngineSchema,
  firstSendIdSchema,
  firstSendSessionId,
  sessionMessageSchema,
  sessionSteerRequestSchema,
  type MessageAttachment,
} from "@lightspeed-ai/platform-shared";
import type { Environment, ModelConfig, ProfileSessionRetention, ProfileSource, SessionView } from "@/api";
import type { ContextEntryView, InteractionValue, ProfileInstructions } from "@lightspeed-ai/sdk";
import {
  refreshDemoCompactionView,
  PROFILE_INSTRUCTIONS_KEY,
  cancelRun,
  closeSession,
  findRun,
  modelOf,
  newSession,
  pushEvent,
  respondInteractions,
  setInstructions,
  startRun,
  steerRun,
  steerQueuedRun,
  unsupportedInputRefusal,
  waitForEvents,
} from "../engine";
import { sessionSummary, type DemoStore, type SessionRecord, type UniverseState } from "../store";
import { badRequest, conflict, intQuery, notFound, readBody, universeFor } from "./common";
import { managedEditAttachment, managedEditRefusal } from "../template-lock";
import { discoverDemoAgents } from "./environments";

/// What a session start consumes from a profile, whichever source it came
/// from. `profileId` is null for inline profiles.
interface ResolvedProfile {
  profileId: string | null;
  metadata: Record<string, string>;
  retention: ProfileSessionRetention | null;
  config: Record<string, unknown>;
  instructions: ProfileInstructions | null;
}

/// `?metadata=key` or `?metadata=key=value`, repeatable. Empty values request
/// key presence; non-empty values request exact matches.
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

export function sessionRoutes(store: DemoStore): Hono {
  const app = new Hono();

  const lookup = (c: Context): { universe: UniverseState; session: SessionRecord } | null => {
    const universe = universeFor(store, c);
    const session = universe?.sessions.get(c.req.param("sessionId") ?? "");
    return universe && session ? { universe, session } : null;
  };

  /// Newest activity first; the cursor is a plain offset because the demo
  /// list is small and never changes underneath a page.
  app.get("/:id/sessions", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const limit = Math.min(intQuery(c, "limit", 50), 200);
    const offset = intQuery(c, "cursor", 0);
    const closed = booleanQuery(c.req.query("closed"));
    const lifecycleControlled = booleanQuery(c.req.query("lifecycleControlled"));
    const subagent = booleanQuery(c.req.query("subagent"));
    const parent = c.req.query("parent") || null;
    // The Sessions page's list (not a lineage lookup) counts as a look.
    if (!parent && universe.onSessionsViewed) {
      const viewed = universe.onSessionsViewed;
      universe.onSessionsViewed = undefined;
      viewed();
    }
    const metadata = metadataQueryFilter(c.req.queries("metadata"));
    const all = [...universe.sessions.values()]
      .filter((record) => !parent || record.view.origin?.parentSessionId === parent)
      .filter((record) => closed === undefined || (record.view.lifecycleStatus === "closed") === closed)
      .filter((record) => subagent === undefined || Boolean(record.view.origin) === subagent)
      // Lifecycle-controlled work follows its root, as the core list does.
      .filter((record) => {
        if (lifecycleControlled === undefined) return true;
        const root = universe.sessions.get(record.view.origin?.rootSessionId ?? record.view.id) ?? record;
        return root.view.lifecycleControlled === lifecycleControlled;
      })
      .filter((record) =>
        Object.entries(metadata).every(([key, value]) => value
          ? record.view.metadata?.[key] === value
          : Object.hasOwn(record.view.metadata ?? {}, key)),
      )
      .sort((a, b) => b.view.updatedAtMs - a.view.updatedAtMs);
    const page = all.slice(offset, offset + limit);
    return c.json({
      sessions: page.map(sessionSummary),
      nextCursor: offset + limit < all.length ? String(offset + limit) : null,
    });
  });

  /// Resolve the default attachment before creating the session so a refused
  /// profile leaves no session behind.
  app.post("/:id/sessions", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{
      submissionId?: string;
      displayName?: string;
      metadata?: Record<string, string>;
      deleteAfterCloseMs?: number | null;
      profile?: ProfileSource;
      engine?: unknown;
      access?: { visibility: "restricted" | "universe" };
    }>(c);
    if (Object.hasOwn(body, "sessionId")) return badRequest(c, "sessionId is read-only");
    const submission = firstSendIdSchema.safeParse(body.submissionId);
    if (!submission.success) return badRequest(c, "invalid submissionId");
    if (Object.hasOwn(body, "displayNameSource")) return badRequest(c, "displayNameSource is read-only");
    const displayName = body.displayName?.trim();
    const name = displayName ? { displayName, displayNameSource: "user" as const } : {};
    if (Object.hasOwn(body, "environment")) return badRequest(c, "environment is not a session creation field; configure environment attachments instead");
    const actions = demoUniverseActions(store, universe);
    if (!actions.has("createSession")) return c.json({ error: "permission required to start a session" }, 403);
    if (!actions.has("setSessionRetention") && body.deleteAfterCloseMs != null) return c.json({ error: "universe permission required for deletion retention: setSessionRetention" }, 403);
    if (body.engine !== undefined && (!actions.has("configureSession") || !actions.has("useResource"))) {
      return c.json({ error: "permission required to launch an environment agent" }, 403);
    }
    const sessionId = submission.data && firstSendSessionId(
      universe.universe.id, store.currentUser.id, submission.data, body.engine !== undefined,
    );
    if (sessionId) {
      if (store.deletedSessions.has(`${universe.universe.id}:${sessionId}`)) return notFound(c);
      const previous = universe.sessions.get(sessionId);
      if (previous) {
        const creator = previous.view.access.createdBy;
        if (creator?.kind !== "actor" || creator.id !== store.currentUser.id) return conflict(c, "Unable to recover this session.");
        return c.json(previous.view);
      }
    }
    if (body.engine !== undefined) {
      const parsed = externalSessionEngineSchema.safeParse(body.engine);
      if (!parsed.success || body.profile !== undefined) return badRequest(c, "choose an environment agent or a profile");
      const { environmentId, agentId, cwd } = parsed.data;
      const environment = universe.environments.get(environmentId);
      if (!environment) return notFound(c, "environment not found");
      const agents = discoverDemoAgents(environment);
      if (!agents) return conflict(c, "environment is unavailable");
      const agent = agents.find((item) => item.agentId === agentId);
      if (!agent) return badRequest(c, "unknown environment agent");
      return c.json(newSession(store, universe, {
        id: sessionId,
        ...name,
        metadata: body.metadata,
        deleteAfterCloseMs: body.deleteAfterCloseMs,
        access: { visibility: body.access?.visibility ?? "restricted", createdBy: { kind: "actor", id: store.currentUser.id } },
        external: { environmentId, agentId, driver: agent.driver, cwd },
      }).view);
    }
    if (!body.profile) return badRequest(c, "profile is required");
    const profile = resolveProfile(universe, body.profile);
    if (!profile) return notFound(c, "not found in engine");
    const config = sessionConfig(profile.config, universe.modelDefaults.agentRun);
    if (!config) return c.json({ error: "No default agent model is selected. Choose a model in Models.", kind: "modelDefaultUnset", modelDefaultSlot: "agentRun" }, 400);
    const resolved = resolveEnvironment(universe, profile);
    if ("error" in resolved) return conflict(c, `engine conflict: ${resolved.error}`);
    const session = newSession(store, universe, {
      id: sessionId,
      ...name,
      metadata: { ...profile.metadata, ...(body.metadata ?? {}) },
      deleteAfterCloseMs: !actions.has("setSessionRetention") ? null : Object.hasOwn(body, "deleteAfterCloseMs")
        ? body.deleteAfterCloseMs
        : profile.retention?.deleteAfterCloseMs,
      config,
      activeEnvironmentId: resolved.environmentId,
      instructions: instructionText(store, profile.instructions),
      access: { visibility: "restricted", createdBy: { kind: "actor", id: store.currentUser.id } },
    });
    return c.json(session.view);
  });

  /// Shares an unshared root session and its sub-agents with the universe,
  /// one way.
  app.post("/:id/sessions/:sessionId/share", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const view = found.session.view;
    if (view.origin) return conflict(c, "a sub-agent's session follows its root session");
    if (view.access?.visibility === "universe") return conflict(c, "the session is already shared");
    const access = { ...view.access, visibility: "universe" as const };
    for (const record of found.universe.sessions.values()) {
      if (record.view.retention.rootSessionId === view.id) record.view.access = access;
    }
    return c.json({ access });
  });

  /// Makes a shared root session private again: its creator and Owners
  /// see it. A bot's sessions stay shared, like the bot.
  app.post("/:id/sessions/:sessionId/unshare", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const view = found.session.view;
    if (view.origin) return conflict(c, "a sub-agent's session follows its root session");
    if (controlledSessionBotId(view.integration, view.metadata)) return conflict(c, "a bot's session follows its bot, which is shared with the universe");
    if (view.access?.visibility !== "universe") return conflict(c, "the session is not shared with the universe");
    const actions = demoUniverseActions(store, found.universe);
    const creator = view.access.createdBy?.kind === "actor" && view.access.createdBy.id === store.currentUser.id;
    if (!actions.has("accessPrivateSessions") && !(creator && actions.has("shareSession"))) return notFound(c, "not found in engine");
    const access = { ...view.access, visibility: "restricted" as const };
    for (const record of found.universe.sessions.values()) {
      if (record.view.retention.rootSessionId === view.id) record.view.access = access;
    }
    return c.json({ access });
  });

  app.get("/:id/sessions/:sessionId", (c) => {
    const found = lookup(c);
    found?.session.onOpen?.();
    if (!found) return notFound(c, "not found in engine");
    const { view, activeContext, showsContext } = found.session;
    return c.json(showsContext
      ? { ...view, activeContext: { ...view.activeContext, revision: activeContext.revision, entries: activeContext.entries } }
      : view);
  });

  /// Renames a session the member may rename; null clears the name.
  app.put("/:id/sessions/:sessionId/name", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const access = found.session.view.access;
    if (!canRenameSession(demoUniverseActions(store, found.universe), access.createdBy?.kind === "actor" && access.createdBy.id === store.currentUser.id, access.visibility === "universe")) {
      return c.json({ error: "universe permission required: controlSession" }, 403);
    }
    const body = await readBody<{ displayName?: unknown }>(c);
    if (Object.hasOwn(body, "displayNameSource")) return badRequest(c, "displayNameSource is read-only");
    const name = typeof body.displayName === "string" ? body.displayName.trim() : body.displayName;
    if (name !== null && (typeof name !== "string" || !name || name.length > 200)) return badRequest(c, "invalid session name");
    found.session.view.displayName = name;
    if (name === null) delete found.session.view.displayNameSource;
    else found.session.view.displayNameSource = "user";
    return c.json(found.session.view);
  });

  /// Put replaces the whole map; an empty map clears it.
  app.put("/:id/sessions/:sessionId/metadata", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const body = await readBody<{ metadata?: Record<string, string> }>(c);
    found.session.view.metadata = body.metadata ?? {};
    return c.json(found.session.view);
  });

  app.put("/:id/sessions/:sessionId/retention", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    if (!canDeleteSession(demoUniverseActions(store, found.universe), found.session.view.access.visibility === "universe")) return c.json({ error: "not permitted to delete this session" }, 403);
    const { session } = found;
    if (session.view.retention.rootSessionId !== session.view.id) {
      return conflict(
        c,
        `engine conflict: retention is owned by ${session.view.retention.rootSessionId}`,
      );
    }
    const body = await readBody<{ deleteAfterCloseMs?: unknown }>(c);
    if (!Object.prototype.hasOwnProperty.call(body, "deleteAfterCloseMs")) {
      return badRequest(c, "deleteAfterCloseMs is required");
    }
    if (
      body.deleteAfterCloseMs !== null
      && (typeof body.deleteAfterCloseMs !== "number" || body.deleteAfterCloseMs <= 0)
    ) {
      return badRequest(c, "deleteAfterCloseMs must be positive or null");
    }
    session.view.retention.deleteAfterCloseMs = body.deleteAfterCloseMs;
    session.view.retention.deleteAtMs = session.view.closedAtMs == null
      || body.deleteAfterCloseMs == null
        ? null
        : session.view.closedAtMs + body.deleteAfterCloseMs;
    for (const child of found.universe.sessions.values()) {
      if (child.view.retention.rootSessionId === session.view.id && child !== session) {
        child.view.retention = { ...session.view.retention };
      }
    }
    return c.json(session.view);
  });

  app.post("/:id/sessions/:sessionId/context/compact", (c) => {
    if (!lookup(c)) return notFound(c, "not found in engine");
    return c.json({ error: "Manual compaction requires a connected engine and is unavailable in the demo." }, 501);
  });

  /// Swaps what the model sees for an active user message or tool result,
  /// keeping its id and source; the transcript keeps the original.
  app.post("/:id/sessions/:sessionId/context/replace", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    if (session.view.activity !== "idle") return conflict(c, "engine conflict: context replacement requires an idle session");
    const body = await readBody<{ entries?: Array<{ entryId: string; text: string }> }>(c);
    const replaced: ContextEntryView[] = [];
    const results = (body.entries ?? []).map(({ entryId, text }) => {
      const index = session.activeContext.entries.findIndex((entry) => entry.id === entryId);
      const entry = session.activeContext.entries[index];
      if (!entry) return { entryId, status: "absent" as const };
      const kind = entry.kind;
      if (kind.type !== "toolResult" && !(kind.type === "message" && kind.role === "user")) {
        return { entryId, status: "failed" as const, failure: { kind: "admissionRejected" as const, message: "only user messages and tool results can be replaced" } };
      }
      const next: ContextEntryView = {
        ...entry, text, preview: text.slice(0, 200), textTruncated: false,
        content: { blobRef: store.putText(text), mime: "text/plain", providerKind: null },
      };
      session.activeContext.entries[index] = next;
      replaced.push(next);
      return { entryId, status: "replaced" as const };
    });
    if (replaced.length > 0) {
      const baseRevision = session.activeContext.revision++;
      pushEvent(session, { type: "contextEntriesReplaced", baseRevision, revision: session.activeContext.revision, entries: replaced }, {}, Date.now());
    }
    return c.json({ contextRevision: session.activeContext.revision, results });
  });

  /// Closing keeps history; `force` cancels active and queued work first.
  /// Environment lifecycles are independent.
  app.post("/:id/sessions/:sessionId/close", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    const access = session.view.access;
    if (!canCloseSession(demoUniverseActions(store, found.universe), access.createdBy?.kind === "actor" && access.createdBy.id === store.currentUser.id, access.visibility === "universe")) {
      return c.json({ error: "not permitted to close this session" }, 403);
    }
    const body = await readBody<{ force?: boolean }>(c);
    if (!closeSession(session, body.force === true)) {
      return conflict(c, "engine conflict: session has active work; close with force to cancel it");
    }
    return c.json(session.view);
  });

  /// Nothing in the demo has an execution to lose; a restart clears the
  /// stopped workflow a debug command can fake.
  app.post("/:id/sessions/:sessionId/restart", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    found.session.view.executionFailure = null;
    return c.json(found.session.view);
  });

  app.delete("/:id/sessions/:sessionId", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    if (!canDeleteSession(demoUniverseActions(store, found.universe), found.session.view.access.visibility === "universe")) return c.json({ error: "not permitted to delete this session" }, 403);
    const { universe, session } = found;
    if (session.view.lifecycleStatus !== "closed") {
      return conflict(c, "engine conflict: only closed sessions can be deleted");
    }
    const descendants = retentionDescendants(universe, session.view.id);
    const cascade = c.req.query("cascade") === "true";
    if (descendants.length > 0 && !cascade) {
      return conflict(c, "engine conflict: session has delegated children; enable cascade");
    }
    const selected = cascade ? [session, ...descendants] : [session];
    if (selected.some((candidate) => candidate.view.lifecycleStatus !== "closed")) {
      return conflict(c, "engine conflict: every session in the subtree must be closed");
    }
    const actions = demoUniverseActions(store, universe);
    if (selected.some((candidate) => !canDeleteSession(actions, candidate.view.access.visibility === "universe"))) {
      return c.json({ error: "not permitted to delete this session subtree" }, 403);
    }
    const deletedAtMs = Date.now();
    for (const candidate of selected.reverse()) {
      for (const timer of candidate.timers) clearTimeout(timer);
      candidate.timers.clear();
      // A parked tail returns now instead of waiting out its poll.
      for (const wake of [...candidate.waiters]) wake();
      store.deletedSessions.set(`${universe.universe.id}:${candidate.view.id}`, { record: candidate, deletedAtMs });
      universe.sessions.delete(candidate.view.id);
    }
    return c.json(sessionSummary(session));
  });

  /// Both history and live following share the public event pagination contract.
  app.get("/:id/sessions/:sessionId/events", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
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
      return badRequest(c, "Invalid event pagination parameters");
    }
    if (direction === "backward") {
      const events = found.session.events;
      const head = events.at(-1)?.cursor.seq ?? 0;
      const through = Math.min(head, before === null ? head : before - 1);
      const lower = Math.max(0, through - Math.min(limit, 500));
      return c.json({
        events: events.filter((event) => event.cursor.seq > lower && event.cursor.seq <= through),
        nextCursor: lower > 0 ? { seq: lower + 1 } : null,
        complete: lower === 0,
        headCursor: { seq: head },
      });
    }
    return c.json(await waitForEvents(found.session, after, Math.min(limit, 500), Math.min(waitMs, 30_000), c.req.raw.signal));
  });

  /// The session follow stream. The demo produces no drafts, so each frame carries
  /// committed events alone. Like the runtime, every connection sends a first frame.
  app.get("/:id/sessions/:sessionId/follow", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const after = Number(c.req.query("after") ?? 0);
    if (!Number.isSafeInteger(after) || after < 0) return badRequest(c, "Invalid follow cursor");
    const { session } = found;
    // Stop when the client aborts the request or stops reading the body.
    const stop = new AbortController();
    const signal = AbortSignal.any([c.req.raw.signal, stop.signal]);
    const encoder = new TextEncoder();
    const body = new ReadableStream<Uint8Array>({
      async start(output) {
        let cursor = after;
        let first = true;
        while (!signal.aborted) {
          const page = await waitForEvents(session, cursor, 500, first ? 0 : 25_000, signal);
          if (signal.aborted) return;
          const events = page.events ?? [];
          if (events.length || first) {
            cursor = events.at(-1)?.cursor.seq ?? cursor;
            output.enqueue(encoder.encode(`event: session/follow/update\ndata: ${JSON.stringify({ events, through: { seq: cursor }, drafts: [] })}\n\n`));
          } else {
            output.enqueue(encoder.encode(": keepalive\n\n"));
          }
          first = false;
        }
      },
      cancel() { stop.abort(); },
    });
    return new Response(body, { headers: { "content-type": "text/event-stream", "cache-control": "no-store" } });
  });

  app.post("/:id/sessions/:sessionId/config/options", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    if (!demoUniverseActions(store, found.universe).has("configureSession")) return c.json({ error: "Operator permission is required." }, 403);
    const { view } = found.session;
    if (view.engine !== "external") return badRequest(c, "Options require an external session.");
    if (view.lifecycleStatus === "closed" || view.activity !== "idle") return conflict(c, "Agent settings require an open, idle session.");
    // The demo's echo agent advertises no configuration controls.
    return c.json({ configRevision: view.configRevision, config: view.config, options: [], requiresConfirmation: false });
  });

  /// Whole-document replace with optimistic concurrency, applied at once:
  /// the demo has no turn boundary to wait for.
  app.put("/:id/sessions/:sessionId/config", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    const body = await readBody<{ config?: unknown; expectedConfigRevision?: unknown }>(c);
    if (!isRecord(body.config)) return badRequest(c, "config must be an object");
    if (typeof body.expectedConfigRevision !== "number") {
      return badRequest(c, "expectedConfigRevision is required");
    }
    if (body.expectedConfigRevision !== session.view.configRevision) {
      return conflict(
        c,
        `engine conflict: expected config revision ${body.expectedConfigRevision}, got ${session.view.configRevision}`,
      );
    }
    // A managed workspace is read-only: it attaches with read access only.
    const edit = managedEditAttachment(store, found.universe, body.config);
    if (edit) return managedEditRefusal(c, edit.owner, edit.workspaceId);
    if (session.view.engine === "external") {
      if (!demoUniverseActions(store, found.universe).has("configureSession")) return c.json({ error: "Operator permission is required." }, 403);
      if (session.view.lifecycleStatus === "closed" || session.view.activity !== "idle") return conflict(c, "Agent settings require an open, idle session.");
      if (body.config.type !== "external" || !isRecord(body.config.options) || Object.keys(body.config.options).length || Object.keys(body.config).length !== 2) {
        return badRequest(c, "The echo agent accepts an external configuration with an empty options map.");
      }
      return c.json(session.view);
    }
    if (body.config.type === "external") return badRequest(c, "External configuration requires an external session.");
    const config = sessionConfig(body.config, modelOf(session.view.config));
    if (!config) return badRequest(c, "Session has no model.");
    session.view.config = config;
    refreshDemoCompactionView(session);
    if (session.view.activeEnvironmentId && !isEnvironmentAttached(config, session.view.activeEnvironmentId)) session.view.activeEnvironmentId = null;
    session.view.configRevision += 1;
    pushEvent(session, {
      type: "sessionConfigChanged",
      revision: session.view.configRevision,
      model: modelOf(config),
    });
    return c.json(session.view);
  });

  app.get("/:id/sessions/:sessionId/instructions", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    const active = session.activeContext.entries
      .filter((entry) => entry.kind.type === "instructions")
      .map((entry) => ({
        key: entry.key ?? null,
        blobRef: entry.content.blobRef,
        preview: entry.preview ?? null,
      }));
    const custom = active.find((entry) => entry.key === PROFILE_INSTRUCTIONS_KEY);
    return c.json({
      text: custom ? store.readText(custom.blobRef) : null,
      contextRevision: session.activeContext.revision,
      active,
    });
  });

  /// Blank text clears the custom entry; the default one always stays.
  app.put("/:id/sessions/:sessionId/instructions", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    const body = await readBody<{ text?: unknown }>(c);
    const text = typeof body.text === "string" && body.text.trim() ? body.text : null;
    if (text !== session.instructions) {
      setInstructions(store, session, text);
      session.activeContext.revision += 1;
      session.view.updatedAtMs = Date.now();
    }
    return c.json(session.view);
  });

  app.post("/:id/sessions/:sessionId/environments/:environmentId/activate", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { universe, session } = found;
    if (session.view.lifecycleStatus === "closed" || session.view.activity !== "idle") {
      return conflict(c, "engine conflict: environment activation requires an idle session");
    }
    if (!grantsEnvironments(session.view.config ?? {})) {
      return conflict(c, "engine conflict: environment activation requires the environments feature");
    }
    const environment = universe.environments.get(c.req.param("environmentId"));
    if (!environment) return notFound(c, "not found in engine");
    if (!usable(environment)) {
      return conflict(
        c,
        `engine conflict: environment is ${environment.status}: ${environment.environmentId}`,
      );
    }
    if (!isEnvironmentAttached(session.view.config, environment.environmentId)) return conflict(c, "engine conflict: environment is not attached to the session");
    session.view.activeEnvironmentId = environment.environmentId;
    session.view.updatedAtMs = Date.now();
    return c.json(session.view);
  });

  app.post("/:id/sessions/:sessionId/environments/deactivate", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    if (session.view.lifecycleStatus === "closed" || session.view.activity !== "idle") {
      return conflict(c, "engine conflict: environment deactivation requires an idle session");
    }
    session.view.activeEnvironmentId = null;
    session.view.updatedAtMs = Date.now();
    return c.json(session.view);
  });

  const missingAttachment = (attachments: readonly MessageAttachment[]) =>
    attachments.find((attachment) => !store.blobs.has(attachment.blobRef))?.blobRef;

  /// Composer attachments: stored like any blob, content-addressed.
  app.post("/:id/attachments", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    if (!demoUniverseActions(store, universe).has("useResource")) {
      return c.json({ error: "universe permission required: useResource" }, 403);
    }
    const body = attachmentUploadSchema.safeParse(await readBody(c));
    if (!body.success) return badRequest(c, "Invalid attachment upload");
    const bytes = Uint8Array.from(atob(body.data.bytesBase64), (char) => char.charCodeAt(0));
    if (bytes.length > MAX_ATTACHMENT_BYTES) return c.json({ error: "Attachment exceeds the 10 MiB limit." }, 413);
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
    const blobRef = `sha256:${[...digest].map((byte) => byte.toString(16).padStart(2, "0")).join("")}`;
    store.blobs.set(blobRef, { blobRef, bytes: bytes.length, bytesBase64: body.data.bytesBase64 });
    return c.json({ blobs: [{ blobRef, bytes: bytes.length }] });
  });

  /// Acceptance boundary: the run is `running` or `queued` on return and
  /// the reply arrives on the tail. `submissionId` dedupes retries.
  app.post("/:id/sessions/:sessionId/messages", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { universe, session } = found;
    const body = sessionMessageSchema.safeParse(await readBody(c));
    if (!body.success) return badRequest(c, body.error.issues[0]?.message ?? "Invalid message");
    if (session.view.lifecycleStatus === "closed") return conflict(c, "engine conflict: session is closed");
    const missing = missingAttachment(body.data.attachments);
    if (missing) return badRequest(c, `blob ${missing} was not found`);
    // The runtime keeps provider identity and API kind fixed per session.
    const pinned = modelFromConfig(session.view.config);
    const override = body.data.options?.model;
    if (session.view.engine === "external" && (body.data.attachments.length || body.data.options)) {
      return badRequest(c, "environment agents accept text messages");
    }
    if (override && pinned && (override.providerId !== pinned.providerId || override.apiKind !== pinned.apiKind)) {
      return badRequest(c, "a run model override must keep the session's provider and API kind");
    }
    // The runtime refuses media the run's model is known not to read before
    // accepting the run, so nothing is recorded.
    const refusal = unsupportedInputRefusal(universe, override ?? pinned, body.data.attachments);
    if (refusal) return c.json({ error: refusal, kind: "inputTypeUnsupported" }, 400);
    const run = startRun(store, universe, session, {
      text: body.data.text,
      media: body.data.attachments,
      origin: `user:${store.currentUser.id}`,
      submissionId: body.data.submissionId,
    });
    return c.json({ run: { id: run.id, status: run.status } });
  });

  app.get("/:id/sessions/:sessionId/runs/:runId", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const run = findRun(found.session, c.req.param("runId"));
    return run ? c.json(run) : notFound(c, "run not found");
  });

  app.post("/:id/sessions/:sessionId/runs/:runId/cancel", (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const run = cancelRun(found.session, c.req.param("runId"));
    if (!run) return notFound(c, "not found in engine");
    return c.json({ run: { id: run.id, status: run.status, startedAtMs: run.startedAtMs } });
  });

  app.post("/:id/sessions/:sessionId/runs/:runId/steer", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const { session } = found;
    const runId = c.req.param("runId");
    const body = sessionSteerRequestSchema.safeParse(await readBody(c));
    if (!body.success) return badRequest(c, body.error.issues[0]?.message ?? "Invalid steering");
    if (body.data.queuedRunId !== undefined) {
      const actions = demoUniverseActions(store, found.universe);
      if (!actions.has("controlSession") || !actions.has("stopSession")) {
        return c.json({ error: "Queued steering requires controlSession and stopSession" }, 403);
      }
      const result = steerQueuedRun(store, found.universe, session, runId, body.data.queuedRunId);
      if (!result) return conflict(c, "The queued message cannot be steered into this run.");
      return c.json({ steeringId: result.steeringId, run: { id: result.run.id, status: result.run.status } });
    }
    const missing = missingAttachment(body.data.attachments);
    if (missing) return badRequest(c, `blob ${missing} was not found`);
    const run = findRun(session, runId);
    if (!run) return notFound(c, "not found in engine");
    const refusal = unsupportedInputRefusal(found.universe, modelFromConfig(session.view.config), body.data.attachments);
    if (refusal) return c.json({ error: refusal, kind: "inputTypeUnsupported" }, 400);
    const { text, attachments, submissionId, enqueueIfFinished } = body.data;
    const origin = `user:${store.currentUser.id}`;
    if (enqueueIfFinished && submissionId) {
      const prior = session.events.find(event => event.joins.submissionId === submissionId
        && event.kind.type === "runSteeringAccepted" && event.kind.runId === runId);
      if (prior?.kind.type === "runSteeringAccepted") {
        return c.json({ steeringId: prior.kind.steeringId, run: { id: run.id, status: run.status } });
      }
    }
    if (enqueueIfFinished && ["completed", "cancelled", "failed"].includes(run.status)) {
      if (session.view.lifecycleStatus === "closed") return conflict(c, "engine conflict: session is closed");
      if (session.view.engine === "external" && attachments.length) return badRequest(c, "environment agents accept text messages");
      const next = startRun(store, found.universe, session, { text, media: attachments, origin, submissionId });
      return c.json({ run: { id: next.id, status: next.status } });
    }
    const steered = steerRun(store, session, runId, text, origin, attachments, submissionId);
    if (!steered) return conflict(c, `run ${runId} is not accepting steering`);
    return c.json({
      steeringId: steered.steeringId,
      run: { id: steered.run.id, status: steered.run.status },
    });
  });

  app.post("/:id/sessions/:sessionId/interactions/respond", async (c) => {
    const found = lookup(c);
    if (!found) return notFound(c, "not found in engine");
    const body = await readBody<{
      responses?: Array<{ interactionId?: unknown; action?: unknown; values?: unknown; note?: unknown }>;
    }>(c);
    if (!Array.isArray(body.responses) || body.responses.length === 0) {
      return badRequest(c, "responses are required");
    }
    if (body.responses.some((response) => response.action !== "accept" && response.action !== "decline")) {
      return badRequest(c, "action must be accept or decline");
    }
    const results = respondInteractions(store, found.universe, found.session, body.responses.map((response) => ({
      interactionId: typeof response.interactionId === "string" ? response.interactionId : "",
      action: response.action === "accept" ? "accept" as const : "decline" as const,
      ...(response.values && typeof response.values === "object" && !Array.isArray(response.values)
        ? { values: response.values as Record<string, InteractionValue> } : {}),
      ...(typeof response.note === "string" && response.note.trim() ? { note: response.note.trim() } : {}),
    })), { kind: "actor", id: store.currentUser.id });
    return c.json({ results });
  });

  return app;
}

function retentionDescendants(universe: UniverseState, parentId: string): SessionRecord[] {
  const descendants: SessionRecord[] = [];
  const pending = [parentId];
  while (pending.length > 0) {
    const parent = pending.shift()!;
    for (const candidate of universe.sessions.values()) {
      if (candidate.view.origin?.parentSessionId !== parent) continue;
      descendants.push(candidate);
      pending.push(candidate.view.id);
    }
  }
  return descendants;
}

function resolveProfile(universe: UniverseState, source: ProfileSource): ResolvedProfile | null {
  if (source.kind === "inline") {
    const profile = source.profile ?? {};
    return {
      profileId: null,
      metadata: isStringMap(profile.metadata) ? profile.metadata : {},
      retention: profile.retention ?? null,
      config: isRecord(profile.config) ? profile.config : {},
      instructions: profile.instructions ?? null,
    };
  }
  const document = universe.profiles.get(source.profileId);
  if (!document) return null;
  const instructions = document.instructions;
  return {
    profileId: document.profileId,
    metadata: isStringMap(document.metadata) ? document.metadata : {},
    retention: document.retention ?? null,
    config: isRecord(document.config) ? document.config : {},
    instructions: isRecord(instructions) ? (instructions as unknown as ProfileInstructions) : null,
  };
}

/// The session's own copy of a profile config, with the model the demo
/// answers as when the profile leaves it open.
function sessionConfig(config: Record<string, unknown>, fallback?: ModelConfig | null): Record<string, unknown> | null {
  const copy = structuredClone(config);
  const model = modelOf(copy) ?? fallback;
  return model ? { ...copy, model: { ...model } } : null;
}

function instructionText(store: DemoStore, instructions: ProfileInstructions | null): string | null {
  if (!instructions) return null;
  return instructions.type === "text" ? instructions.text : store.readText(instructions.blobRef);
}

/// Profiles select resources whose lifecycle is managed independently.
function resolveEnvironment(
  universe: UniverseState,
  profile: ResolvedProfile,
): { environmentId: string | null } | { error: string } {
  if (environmentAttachments(profile.config).some((attachment) => attachment.inherit)) return { error: "inherited environments require a parent session" };
  const environmentId = defaultEnvironmentAttachment(profile.config)?.environmentId;
  if (!environmentId) return { environmentId: null };
  if (!isEnvironmentAttached(profile.config, environmentId)) return { error: `environment is not attached: ${environmentId}` };
  const environment = universe.environments.get(environmentId);
  if (!environment) return { error: `environment not found: ${environmentId}` };
  if (!usable(environment)) return { error: `environment is ${environment.status}: ${environmentId}` };
  return { environmentId };
}

/// Provisioning, powered-down and disconnected environments are valid
/// activation targets; a terminal or terminating one is not.
function usable(environment: Environment): boolean {
  return (
    environment.state !== "closed" &&
    environment.state !== "closing" &&
    environment.state !== "failed"
  );
}

function grantsEnvironments(config: NonNullable<SessionView["config"]>): boolean {
  const features = config.features;
  return isRecord(features) && Boolean(features.environments);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function isStringMap(value: unknown): value is Record<string, string> {
  return isRecord(value) && Object.values(value).every((entry) => typeof entry === "string");
}
