import type { ActiveRun, TranscriptEntry, TranscriptQuestion, TranscriptRunSummary } from "./transcript.js";
import { foldQuestions } from "./questions.js";
import { isEmphasizedToolFailure } from "./tool-failures.js";

/// One level of structure over the flat transcript: the entries a run
/// produced, between the input that started it and the summary that ended
/// it. The view folds a finished section's work behind a strip and leaves
/// the final reply visible; a live section stays open while it streams.

export type TranscriptMessage = Extract<TranscriptEntry, { kind: "message" }>;

export interface RunSection {
  kind: "run";
  key: string;
  runId?: string;
  /// The user message that started the run, when it is in the loaded window.
  input?: TranscriptMessage;
  /// Everything the run did: thinking, tool calls, interim notes, steering
  /// input, and system entries appended mid-run, in order.
  work: TranscriptEntry[];
  /// The recorded output of a finished run, shown outside the fold.
  reply?: TranscriptMessage;
  /// Questions a finished run asked, shown outside the fold above the
  /// reply: open ones stay answerable, settled ones show their answer. A
  /// live run keeps them in its work, where they were asked.
  questions?: TranscriptQuestion[];
  summary?: TranscriptRunSummary;
  /// The engine is still executing this run.
  live: boolean;
  /// A local send is waiting for its first live or terminal update.
  starting?: boolean;
}

export type TranscriptSystemEntry = Extract<TranscriptEntry, { kind: "system" }>;

export type TranscriptSection =
  | RunSection
  /// Consecutive instruction and catalog entries between runs, one chips row.
  | { kind: "system"; key: string; entries: TranscriptSystemEntry[] }
  | { kind: "entry"; key: string; entry: TranscriptEntry };

/// Group entries into run sections. Session-level markers outside any run
/// stay top-level. A run whose end is not loaded (window cut, session closed
/// mid-run) folds like a finished one, without an outcome. When the engine
/// reports an active run that has produced nothing yet, an empty live
/// section stands in for it so the status row has a home.
export function sectionsByRun(
  transcript: TranscriptEntry[],
  activeRun: ActiveRun | null,
): TranscriptSection[] {
  const entries = foldQuestions(transcript);
  const sections: TranscriptSection[] = [];
  let open: RunSection | null = null;

  const close = (section: RunSection) => {
    const questions = section.work.filter((entry): entry is TranscriptQuestion => entry.kind === "question");
    if (questions.length) {
      section.questions = questions;
      section.work = section.work.filter((entry) => entry.kind !== "question");
    }
    const outputRef = section.summary?.outputContentRef;
    for (let index = section.work.length - 1; index >= 0; index -= 1) {
      const entry = section.work[index]!;
      if (entry.kind !== "message" || entry.role !== "assistant") continue;
      // A completion identifies its output by CAS reference. Without one, a
      // native run's last message is its reply; an external agent's message
      // is a reply only when the run recorded it as output.
      let matches: boolean;
      if (outputRef != null) matches = entry.runId === section.runId && entry.contentRef === outputRef;
      else matches = !entry.external && outputRef === undefined && index === section.work.length - 1;
      if (matches) {
        section.reply = entry;
        section.work = section.work.filter((_, i) => i !== index);
        break;
      }
    }
    sections.push(section);
  };
  const start = (input: TranscriptMessage | undefined, first: TranscriptEntry): RunSection => {
    const runId = input?.runId ?? ("runId" in first ? first.runId : undefined);
    return {
      kind: "run",
      key: input?.key ?? (runId ? `run-${runId}` : `run-at-${first.key}`),
      ...(runId ? { runId } : {}),
      ...(input ? { input } : {}),
      work: [],
      live: false,
    };
  };

  for (const entry of entries) {
    if (entry.kind === "message" && entry.role === "user" && !entry.steering) {
      if (open) close(open);
      open = start(entry, entry);
      continue;
    }
    if (entry.kind === "run-summary") {
      // A queued or partially loaded run can end while another run is open.
      // Its outcome must never close or relabel that other run's work.
      if (open?.runId && open.runId !== entry.runId) {
        close({ ...start(undefined, entry), summary: entry });
        continue;
      }
      const section = open ?? { kind: "run" as const, key: entry.key, runId: entry.runId, work: [], live: false };
      section.summary = entry;
      section.runId ??= entry.runId;
      close(section);
      open = null;
      continue;
    }
    if (entry.kind === "system" && !open) {
      const last = sections.at(-1);
      if (last?.kind === "system") {
        last.entries.push(entry);
      } else {
        sections.push({ kind: "system", key: entry.key, entries: [entry] });
      }
      continue;
    }
    if (entry.kind === "question" && !open) {
      // Asked by a run that has already ended in this window: it joins
      // that run, never a second section with the same run.
      const owner = [...sections].reverse().find((section): section is RunSection =>
        section.kind === "run" && section.runId === entry.runId);
      if (owner) {
        owner.questions = [...(owner.questions ?? []), entry];
        continue;
      }
    }
    // What a run stopped by ending is noted right after its end.
    if ((entry.kind === "marker" || entry.kind === "agent-note" || entry.kind === "runtime-note") && !open) {
      sections.push({ kind: "entry", key: entry.key, entry });
      continue;
    }
    if (!open) open = start(undefined, entry);
    if (!open.runId && "runId" in entry && entry.runId) open.runId = entry.runId;
    appendWork(open.work, entry);
  }

  if (open) {
    if (activeRun && (!open.runId || open.runId === activeRun.runId)) {
      open.live = true;
      open.runId ??= activeRun.runId;
      sections.push(open);
    } else {
      close(open);
    }
  } else if (activeRun) {
    sections.push({ kind: "run", key: `run-${activeRun.runId}`, runId: activeRun.runId, work: [], live: true });
  }
  return sections;
}

/// Whether two builds of a section draw the same. Sections are rebuilt on
/// every transcript change, but the reducer keeps unchanged entries by
/// identity, so a finished run compares equal and can skip rendering.
export function sameRunSection(a: RunSection, b: RunSection): boolean {
  return a === b || (
    a.key === b.key && a.runId === b.runId && a.live === b.live && a.starting === b.starting
    && a.input === b.input && a.reply === b.reply && a.summary === b.summary
    && (a.questions?.length ?? 0) === (b.questions?.length ?? 0)
    && (a.questions ?? []).every((entry, index) => entry === b.questions?.[index])
    && a.work.length === b.work.length && a.work.every((entry, index) => entry === b.work[index])
  );
}

/// Completions splits fields of one native message into separate entries.
/// Present its reasoning before its text, within that turn only. Providers
/// with ordered output items retain their original order.
function appendWork(work: TranscriptEntry[], entry: TranscriptEntry) {
  let index = work.length;
  if (entry.kind === "reasoning" && entry.providerKind === "openai.completions.reasoning_state"
    && entry.runId !== undefined && entry.turnId !== undefined) {
    while (index > 0) {
      const previous = work[index - 1]!;
      if (previous.kind !== "message" || previous.role !== "assistant"
        || previous.providerKind !== "openai.completions.message"
        || previous.runId !== entry.runId || previous.turnId !== entry.turnId) break;
      index -= 1;
    }
  }
  work.splice(index, 0, entry);
}

/// Tool call counts and the activity families a section touched, for the
/// folded strip.
export function sectionActivity(section: RunSection): {
  toolCalls: number;
  /// Failures that warrant a badge; environment attempts stay in the details.
  failedCalls: number;
  groups: string[];
  thinking: boolean;
} {
  let toolCalls = 0;
  let failedCalls = 0;
  let thinking = false;
  const groups = new Set<string>();
  for (const entry of section.work) {
    if (entry.kind === "reasoning") {
      thinking = true;
    } else if (entry.kind === "tool-group") {
      for (const call of entry.calls) {
        toolCalls += 1;
        if (isEmphasizedToolFailure(call)) failedCalls += 1;
        groups.add(call.display?.group ?? "other");
      }
    }
  }
  return { toolCalls, failedCalls, groups: [...groups], thinking };
}
