import type { ContextEntryView } from "@lightspeed-ai/sdk";
import type { SessionRunView } from "@/api";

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

const REDACTED = "removed by operator]";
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

function alreadyRedacted(entry: ContextEntryView): boolean {
  return (entry.text ?? entry.preview ?? "").endsWith(REDACTED);
}

type RunFacts = Pick<SessionRunView, "id" | "status" | "failure">;

/// What the latest failed run offers to repair: entries its failure message
/// names, then the input and steering of every run since the last one that
/// completed, in context order. An image that broke one run is still there
/// after the next message fails too, so the whole failed streak counts. Only
/// active, replaceable entries that are not already redacted count. A run's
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
    .filter((entry) => isReplaceable(entry) && !alreadyRedacted(entry))
    .flatMap((entry): RepairTarget[] => {
      const source = entry.source;
      const input = (source?.type === "runInput" || source?.type === "steering") && streak.has(source.runId);
      return named.has(entry.id) || input ? [{ entry, named: named.has(entry.id) }] : [];
    });
  return [...targets.filter((target) => target.named), ...targets.filter((target) => !target.named)];
}

/// The repair a session's chat offers, if any: only to a caller who may
/// control the session, while it is open and nothing runs or waits (the
/// runtime refuses replacement during an active run), and only for the
/// latest run once it has failed.
export function repairOffer({ canControl, closed, busy, runs, entries }: {
  canControl: boolean;
  closed: boolean;
  /// A run is active or queued, or a message is on its way.
  busy: boolean;
  runs: readonly SessionRunView[] | undefined;
  entries: readonly ContextEntryView[] | undefined;
}): { run: SessionRunView; targets: RepairTarget[] } | null {
  const run = runs?.[0];
  if (!canControl || closed || busy || !run) return null;
  const targets = repairTargets(runs, entries);
  return targets.length > 0 ? { run, targets } : null;
}

/// The starting choice for each target: redact what the failure names;
/// failing that, the media the failed runs sent. Anything else starts as
/// Keep, so a passing provider failure cannot wipe a good message with one
/// click.
export function defaultChoices(targets: readonly RepairTarget[]): Record<string, RepairChoice> {
  const pick = targets.some((target) => target.named)
    ? (target: RepairTarget) => target.named
    : (target: RepairTarget) => Boolean(target.entry.content.mediaHandle);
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
