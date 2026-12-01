import { useQuery } from "@tanstack/react-query";
import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { api, type SessionEventsPage, type SessionRunView } from "@/api";

/// Context repair, as the CLI's `session context replace|redact` does it:
/// `session/context/replace` swaps what the model sees for an active user
/// message or tool result, in place. The transcript keeps the original.

/// How one entry is repaired: left as it is, swapped for the standard
/// placeholder, or swapped for text the user writes.
export type RepairChoice = { action: "keep" } | { action: "redact" } | { action: "replace"; text: string };

/// Why an entry is offered: the failure names it, it is input of the failed
/// streak still in context, or, for a rejection that named nothing, it is
/// one of the entries a rejection is plausibly about.
export type RepairReason = "named" | "input" | "candidate";

export interface RepairTarget {
  entry: ContextEntryView;
  reason: RepairReason;
  /// For a tool result: the name of the tool that produced it, when its call
  /// is still in context.
  toolName?: string;
}

const OUTPUT_FAILURES: ReadonlySet<string> = new Set(["limitExceeded", "outputTruncated"]);

/// Only these kinds take a replacement.
export function isReplaceable(entry: ContextEntryView): boolean {
  return entry.kind.type === "toolResult" || (entry.kind.type === "message" && entry.kind.role === "user");
}

/// The standard placeholder for a redacted entry, the same text as the CLI's
/// `redact`. Media keeps its handle so the model can still tell what was removed.
export function redactionPlaceholder(entry: ContextEntryView): string | null {
  if (entry.kind.type === "toolResult") return "[tool result removed by operator]";
  if (entry.kind.type !== "message" || entry.kind.role !== "user") return null;
  const handle = entry.content.mediaHandle;
  if (!handle) return "[message removed by operator]";
  const preview = entry.preview ?? "";
  const head = preview.startsWith("[") && preview.endsWith("]") ? preview.slice(1, -1) : "media";
  return `[${head} · ${handle} · removed by operator]`;
}

type RunFacts = Pick<SessionRunView, "id" | "status" | "failure">;

/// What the latest failed run offers to repair, in this order:
///
/// 1. entries the failure attributes (`failure.entryIds`) that are still in
///    the active context; ids the session already withdrew need no repair;
/// 2. input and steering of every run since the last completed one that is
///    still in context: a content filter, for one, leaves the refused input
///    there, and every later run sends it again;
/// 3. for a rejection that attributes nothing repairable, what a rejection
///    is plausibly about, newest first: entries that carry media, and the tool results of
///    the failed streak's last tool batch.
///
/// Only active, replaceable entries count, each once. A turn limit or a
/// cut-off response is about the run's output, so it offers nothing.
///
/// `runs` is newest first, as `session/read` lists them.
export function repairTargets(
  runs: readonly RunFacts[] | undefined,
  entries: readonly ContextEntryView[] | undefined,
): RepairTarget[] {
  const latest = runs?.[0];
  if (!latest || latest.status !== "failed" || !entries) return [];
  const failure = latest.failure;
  if (failure && OUTPUT_FAILURES.has(failure.kind)) return [];
  const streak: string[] = [];
  for (const run of runs ?? []) {
    if (run.status !== "failed" && run.status !== "cancelled") break;
    streak.push(run.id);
  }
  const toolNames = new Map<string, string>();
  for (const entry of entries) if (entry.kind.type === "toolCall") toolNames.set(entry.kind.callId, entry.kind.name);
  const replaceable = entries.filter(isReplaceable);
  const offered = new Set<string>();
  const targets: RepairTarget[] = [];
  const offer = (entry: ContextEntryView, reason: RepairReason) => {
    if (offered.has(entry.id)) return;
    offered.add(entry.id);
    const toolName = entry.kind.type === "toolResult" ? toolNames.get(entry.kind.callId) : undefined;
    targets.push(toolName ? { entry, reason, toolName } : { entry, reason });
  };

  const attributed = new Set(failure?.entryIds ?? []);
  for (const entry of replaceable) if (attributed.has(entry.id)) offer(entry, "named");
  for (const entry of replaceable) {
    const source = entry.source;
    if ((source?.type === "runInput" || source?.type === "steering") && streak.includes(source.runId)) offer(entry, "input");
  }
  if (causeIsOpen(failure, entries)) {
    const batch = lastToolBatch(replaceable, streak);
    for (const entry of [...replaceable].reverse()) {
      if (entry.content.mediaHandle || batch.has(entry.id)) offer(entry, "candidate");
    }
  }
  return targets;
}

/// Whether a rejection leaves its cause open: it names no entry, or it names
/// only entries still in the context that take no replacement (a model's own
/// output, say). Entries it names that have left the context were withdrawn,
/// which settles it.
function causeIsOpen(failure: RunFacts["failure"], entries: readonly ContextEntryView[]): boolean {
  if (failure?.kind !== "requestRejected") return false;
  const ids = new Set(failure.entryIds ?? []);
  if (ids.size === 0) return true;
  const active = entries.filter((entry) => ids.has(entry.id));
  return active.length > 0 && !active.some(isReplaceable);
}

/// The tool results the failed streak's last tool batch appended: of the
/// newest streak run that has tool results in context, those sharing the
/// last one's batch (or, without a batch id, its turn).
function lastToolBatch(entries: readonly ContextEntryView[], streak: readonly string[]): Set<string> {
  const results = entries.filter((entry) => entry.kind.type === "toolResult" && entry.source?.type === "tool");
  const batchOf = (entry: ContextEntryView) =>
    entry.source?.type === "tool" ? `${entry.source.runId}/${entry.source.batchId ?? entry.source.turnId}` : "";
  for (const runId of streak) {
    const own = results.filter((entry) => entry.source?.type === "tool" && entry.source.runId === runId);
    const last = own.at(-1);
    if (last) return new Set(own.filter((entry) => batchOf(entry) === batchOf(last)).map((entry) => entry.id));
  }
  return new Set();
}

type SessionEvent = NonNullable<SessionEventsPage["events"]>[number];

/// Entries replaced since `runId` failed, read from the session's latest
/// events. A replacement keeps the entry's id and source, so these events are
/// the only record that a repair happened. Null when the failure is not among
/// the events, so it cannot tell.
export function replacedSinceFailure(events: readonly SessionEvent[], runId: string): Set<string> | null {
  const failedAt = events.find((event) => event.kind.type === "runFailed" && event.kind.runId === runId)?.cursor.seq;
  if (failedAt === undefined) return null;
  const replaced = new Set<string>();
  for (const event of events) {
    if (event.cursor.seq > failedAt && event.kind.type === "contextEntriesReplaced") {
      for (const entry of event.kind.entries) replaced.add(entry.id);
    }
  }
  return replaced;
}

/// An entry the failure names, or media the failed runs sent: repairing
/// anything else rarely fixes a run that failed for another reason than a
/// rejection, so a timeout or a passing provider error offers no repair.
function likelyCulprit(target: RepairTarget): boolean {
  return target.reason === "named" || (target.reason === "input" && Boolean(target.entry.content.mediaHandle));
}

interface OfferInput {
  canControl: boolean;
  closed: boolean;
  /// A run is active or queued, or a message is on its way.
  busy: boolean;
  runs: readonly SessionRunView[] | undefined;
  entries: readonly ContextEntryView[] | undefined;
}

/// The repair a session's chat offers, if any: only to a caller who may
/// control the session, while it is open and nothing runs or waits (the
/// runtime refuses replacement during an active run), for the latest run
/// once it has failed, and only while something is left that has not been
/// replaced since: an entry the failure names or media the failed runs sent,
/// or anything at all for a rejection that named nothing. `replaced` is null or absent until the events
/// say what has been.
export function repairOffer({ canControl, closed, busy, runs, entries, replaced }: OfferInput & {
  replaced: ReadonlySet<string> | null | undefined;
}): { run: SessionRunView; targets: RepairTarget[] } | null {
  const run = runs?.[0];
  if (!canControl || closed || busy || !run || !replaced) return null;
  const targets = repairTargets(runs, entries).filter((target) => !replaced.has(target.entry.id));
  // A rejection whose cause is open offers whatever is left; one that named
  // repairable entries is settled once they are, like any other failure.
  const offered = causeIsOpen(run.failure, entries ?? []) ? targets.length > 0 : targets.some(likelyCulprit);
  return offered ? { run, targets } : null;
}

/// How many of the latest events the repair check reads. A failure further
/// back is not offered: that much has happened since.
const EVENT_WINDOW = 100;
const NOTHING_REPLACED: ReadonlySet<string> = new Set();

export const repairEventsKey = (universeId: string, sessionId: string) => ["session-repair-events", universeId, sessionId];

/// repairOffer for a session's chat. The latest events are read only once
/// the session alone would offer a repair, and nothing is offered until they
/// have loaded.
export function useRepairOffer({ universeId, sessionId, ...input }: OfferInput & { universeId: string; sessionId: string }) {
  const runId = repairOffer({ ...input, replaced: NOTHING_REPLACED })?.run.id;
  const events = useQuery({
    queryKey: [...repairEventsKey(universeId, sessionId), runId],
    queryFn: ({ signal }) => api<SessionEventsPage>(
      "GET",
      `/api/ui/universes/${encodeURIComponent(universeId)}/sessions/${encodeURIComponent(sessionId)}/events?direction=backward&limit=${EVENT_WINDOW}`,
      undefined,
      signal,
    ),
    enabled: runId !== undefined,
  });
  if (runId === undefined || !events.data) return null;
  return repairOffer({ ...input, replaced: replacedSinceFailure(events.data.events ?? [], runId) });
}

/// The starting choice for each target: redact what the failure names;
/// failing that, the media the failed runs sent. Anything else starts as
/// Keep, so a passing provider failure cannot wipe a good message with one
/// click, and the person decides about the other possible causes.
export function defaultChoices(targets: readonly RepairTarget[]): Record<string, RepairChoice> {
  const pick = targets.some((target) => target.reason === "named")
    ? (target: RepairTarget) => target.reason === "named"
    : likelyCulprit;
  return Object.fromEntries(targets.map((target) => [
    target.entry.id,
    pick(target) ? { action: "redact" } : { action: "keep" },
  ]));
}

/// The text each chosen entry gets, in the shape the repair route takes.
/// A replacement with no text is not sent.
export function replacements(
  targets: readonly RepairTarget[],
  choices: Readonly<Record<string, RepairChoice>>,
): Array<{ entryId: string; text: string }> {
  return targets.flatMap(({ entry }) => {
    const choice = choices[entry.id];
    if (choice?.action === "redact") {
      const text = redactionPlaceholder(entry);
      return text ? [{ entryId: entry.id, text }] : [];
    }
    if (choice?.action === "replace" && choice.text.trim()) return [{ entryId: entry.id, text: choice.text }];
    return [];
  });
}
