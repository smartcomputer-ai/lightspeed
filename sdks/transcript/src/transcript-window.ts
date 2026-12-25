import { transcriptMetadata } from "@lightspeed-ai/sdk";
import type { SessionEventView as SessionEvent, RunSummaryView as SessionRunView } from "@lightspeed-ai/sdk";
import { annotateMessages, applyEvents, emptyTranscript, MESSAGE_METADATA_EVENTS, reconcileRuns, type TranscriptState } from "./transcript.js";

/** A contiguous loaded window, with independent historical and live state.
 * Older events are folded chronologically into a fresh projection. Only its
 * display and projection indexes replace the current transcript; old lifecycle
 * events never re-enter the live controls or trigger session refetches.
 *
 * Message times and authors come from the whole loaded window, so they are
 * derived again whenever an older page or a relevant live event arrives,
 * and never for the run-progress events in between.
 */
export class TranscriptWindow {
  private events = new Map<number, SessionEvent>();
  state = emptyTranscript();

  private readonly sessionId: string | undefined;

  constructor(sessionId?: string) { this.sessionId = sessionId; }

  append(events: SessionEvent[]) {
    const fresh = this.remember(events);
    const next = applyEvents(this.state, fresh);
    this.state = fresh.some((event) => MESSAGE_METADATA_EVENTS.has(event.kind.type)) ? this.annotate(next) : next;
  }

  prepend(events: SessionEvent[]) {
    if (this.remember(events).length === 0) return;
    const live = this.state;
    const base = emptyTranscript();
    // Snapshot-supplied start times stay authoritative even while the event
    // window still begins inside that run. Usage completeness remains separate.
    base.runStartedAtMs = new Map(live.runStartedAtMs);
    base.unstartedRuns = new Set(live.unstartedRuns);
    const rebuilt = applyEvents(base, [...this.events.values()].sort(bySequence));
    // Preserve mounted group identities when an older page supplies the start
    // of a previously displayed continuation. The scroller anchors DOM nodes.
    const keys = new Map(live.entries.flatMap((entry) => entry.kind === "tool-group"
      ? entry.calls.map((call) => [call.callId, entry.key] as const) : []));
    const used = new Set<string>();
    rebuilt.entries = rebuilt.entries.map((entry) => {
      if (entry.kind !== "tool-group") return entry;
      const key = entry.calls.map((call) => keys.get(call.callId)).find((key) => key && !used.has(key));
      if (!key) return entry;
      used.add(key);
      return { ...entry, key };
    });
    // An older page can reveal a queued request before the loaded start.
    // Keep the mounted progress marker's key and hydrate its run attribution.
    const compaction = live.compaction && rebuilt.compaction
      ? { ...live.compaction, runId: live.compaction.runId ?? rebuilt.compaction.runId }
      : live.compaction;
    if (compaction && rebuilt.compaction) {
      const rebuiltKey = rebuilt.compaction.markerKey;
      rebuilt.entries = rebuilt.entries.map((entry) => entry.key === rebuiltKey
        ? { ...entry, key: compaction.markerKey } : entry);
    }
    this.state = this.annotate({
      ...rebuilt,
      activeRun: live.activeRun,
      queuedRuns: live.queuedRuns,
      runPhases: live.runPhases,
      runBySubmission: live.runBySubmission,
      steeringBySubmission: live.steeringBySubmission,
      runRevision: live.runRevision,
      closed: live.closed,
      compaction,
    });
  }

  reconcile(runs: SessionRunView[]) {
    this.state = reconcileRuns(this.state, runs);
  }

  private annotate(state: TranscriptState): TranscriptState {
    const events = [...this.events.values()];
    const sessionId = this.sessionId ?? events[0]?.sessionId;
    return sessionId ? annotateMessages(state, transcriptMetadata(sessionId, events)) : state;
  }

  private remember(events: SessionEvent[]) {
    const fresh: SessionEvent[] = [];
    for (const event of events) {
      if (this.events.has(event.cursor.seq)) continue;
      this.events.set(event.cursor.seq, event);
      fresh.push(event);
    }
    return fresh.sort(bySequence);
  }
}

function bySequence(a: SessionEvent, b: SessionEvent) { return a.cursor.seq - b.cursor.seq; }
