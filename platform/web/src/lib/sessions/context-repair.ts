import { useQuery } from "@tanstack/react-query";
import type { ContextEntryView } from "@lightspeed-ai/sdk";
import { api, type SessionEventsPage, type SessionRunView } from "@/api";

/// Context repair, as the CLI's `session context replace|redact` does it:
/// `session/context/replace` swaps what the model sees for an active user
/// message or tool result, in place. The transcript keeps the original.

/// How one entry is repaired: left as it is, swapped for the standard
/// placeholder, or swapped for text the user writes.
export type RepairChoice = { action: "keep" } | { action: "redact" } | { action: "replace"; text: string };

export interface RepairTarget {
  entry: ContextEntryView;
  /// The failure message names this entry (`context entry 12`).
  named: boolean;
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

/// Entry ids a failure message names: adapters that refuse a request before
/// sending it say `context entry <n>`, which the API lists as `item_<n>`, and
/// a context-limit failure names its largest entry as `item_<n>`.
export function namedEntryIds(message: string | null | undefined): string[] {
  const ids = new Set<string>();
  for (const match of (message ?? "").matchAll(/\b(?:context entry |item_)(\d+)\b/g)) ids.add(`item_${match[1]}`);
  return [...ids];
}

type RunFacts = Pick<SessionRunView, "id" | "status" | "failure">;

/// What the latest failed run offers to repair: entries its failure message
/// names, then the input and steering of every run since the last one that
/// completed, in context order. An image that broke one run is still there
/// after the next message fails too, so the whole failed streak counts. Only
/// active, replaceable entries count. A run's
/// later work (model output, tool results) is not offered unless named: the
/// input is what every later run sends again. A turn limit or a cut-off
/// response is about the run's output, so it offers nothing.
///
/// `runs` is newest first, as `session/read` lists them.
export function repairTargets(
  runs: readonly RunFacts[] | undefined,
  entries: readonly ContextEntryView[] | undefined,
): RepairTarget[] {
  const latest = runs?.[0];
  if (!latest || latest.status !== "failed" || !entries) return [];
  if (latest.failure && OUTPUT_FAILURES.has(latest.failure.kind)) return [];
  const streak = new Set<string>();
  for (const run of runs ?? []) {
    if (run.status !== "failed" && run.status !== "cancelled") break;
    streak.add(run.id);
  }
  const named = new Set(namedEntryIds(latest.failure?.message));
  const targets = entries
    .filter(isReplaceable)
    .flatMap((entry): RepairTarget[] => {
      const source = entry.source;
      const input = (source?.type === "runInput" || source?.type === "steering") && streak.has(source.runId);
      return named.has(entry.id) || input ? [{ entry, named: named.has(entry.id) }] : [];
    });
  return [...targets.filter((target) => target.named), ...targets.filter((target) => !target.named)];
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
/// anything else rarely fixes a run, so a timeout or a passing provider
/// error offers no repair.
function likelyCulprit(target: RepairTarget): boolean {
  return target.named || Boolean(target.entry.content.mediaHandle);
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
/// once it has failed, and only while a likely culprit has not been replaced
/// since. `replaced` is null or absent until the events say what has been.
export function repairOffer({ canControl, closed, busy, runs, entries, replaced }: OfferInput & {
  replaced: ReadonlySet<string> | null | undefined;
}): { run: SessionRunView; targets: RepairTarget[] } | null {
  const run = runs?.[0];
  if (!canControl || closed || busy || !run || !replaced) return null;
  const targets = repairTargets(runs, entries).filter((target) => !replaced.has(target.entry.id));
  return targets.some(likelyCulprit) ? { run, targets } : null;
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
/// click.
export function defaultChoices(targets: readonly RepairTarget[]): Record<string, RepairChoice> {
  const pick = targets.some((target) => target.named)
    ? (target: RepairTarget) => target.named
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
