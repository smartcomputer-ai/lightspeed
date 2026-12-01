import { LightspeedTransportError, type SessionDraftItemView } from "@lightspeed-ai/sdk";
import { useCallback, useEffect, useRef, useState } from "react";
import type { SessionEventsPage, SessionRunView } from "@/api";
import { emptyTranscript, type TranscriptState } from "./transcript";
import { consumeFollow, withFollowDrafts } from "./follow";
import { TranscriptWindow } from "./transcript-window";
import { isTransientReadError } from "@/lib/read-errors";
import { readResponseBody } from "@/lib/response-body";

export interface SessionTail {
  transcript: TranscriptState;
  phase: "loading" | "live";
  error: string | null;
  errorIsTransient: boolean;
  hasOlder: boolean;
  loadingOlder: boolean;
  historyError: string | null;
  historyErrorIsTransient: boolean;
  historyRevision: number;
  loadOlder: () => void;
  reconcileRuns: (runs: SessionRunView[]) => void;
}

const PAGE_LIMIT = 500;
const REQUEST_GRACE_MS = 10_000;
const ROTATE_SLEEP_MS = 250;
const RETRY_SLEEP_MS = 3_000;

type TailState = Omit<SessionTail, "loadOlder" | "reconcileRuns"> & { scope?: string };
const initialState = (): TailState => ({
  transcript: emptyTranscript(), phase: "loading", error: null, errorIsTransient: false,
  hasOlder: false, loadingOlder: false, historyError: null, historyErrorIsTransient: false, historyRevision: 0,
});

/** The first history page fences the live cursor. Older-page requests and
 * the session follow stream then run independently, sharing only a synchronous merge.
 * No event cap or jump-to-head can discard retained history.
 */
export function useSessionTail(universeId: string, sessionId: string): SessionTail {
  const scope = JSON.stringify([universeId, sessionId]);
  const [tail, setTail] = useState<TailState>(initialState);
  const reconcileRef = useRef<(runs: SessionRunView[]) => void>(() => undefined);
  const olderRef = useRef<() => void>(() => undefined);
  const reconcile = useCallback((runs: SessionRunView[]) => reconcileRef.current(runs), []);
  const loadOlder = useCallback(() => olderRef.current(), []);

  useEffect(() => {
    const abort = new AbortController();
    const signal = abort.signal;
    const window = new TranscriptWindow(sessionId);
    let cursor = 0;
    let before: number | null = null;
    let live = false;
    let drafts: readonly SessionDraftItemView[] = [];
    const visible = () => withFollowDrafts(window.state, drafts);
    let loadingOlder = false;
    let historyRevision = 0;
    setTail({ ...initialState(), scope });
    const push = (patch: Partial<TailState>) => {
      if (signal.aborted) return;
      setTail((prev) => ({ ...prev, ...patch }));
    };
    reconcileRef.current = (runs) => {
      if (signal.aborted || !live) return;
      const previous = window.state;
      window.reconcile(runs);
      if (window.state !== previous) push({ transcript: visible() });
    };

    olderRef.current = () => {
      if (!live || loadingOlder || before === null || signal.aborted) return;
      loadingOlder = true;
      const requestedBefore = before;
      push({ loadingOlder: true, historyError: null });
      void (async () => {
        let retry = RETRY_SLEEP_MS;
        while (!signal.aborted) {
          try {
            const response = await fetchHistory(universeId, sessionId, requestedBefore, signal);
            if (signal.aborted) return;
            if (!response.complete && (!response.nextCursor || response.nextCursor.seq >= requestedBefore)) {
              throw new Error("History cursor did not advance");
            }
            window.prepend(response.events ?? []);
            before = !response.complete ? response.nextCursor!.seq : null;
            loadingOlder = false;
            push({ transcript: visible(), hasOlder: before !== null,
              loadingOlder: false, historyError: null, historyRevision: ++historyRevision });
            return;
          } catch (error) {
            if (signal.aborted) return;
            push({ historyError: errorText(error), historyErrorIsTransient: isTransientReadError(error) });
            await sleep(retry, signal);
            retry = Math.min(retry * 2, 30_000);
          }
        }
      })();
    };

    void (async () => {
      while (!signal.aborted && !live) {
        try {
          const response = await fetchHistory(universeId, sessionId, null, signal);
          if (signal.aborted) return;
          if (!response.complete && !response.nextCursor) throw new Error("Missing history cursor");
          window.append(response.events ?? []);
          // Only the INITIAL history fence can initialize live consumption.
          // Older requests must never move the independently advancing cursor.
          if (!response.headCursor) throw new Error("Missing history head cursor");
          cursor = response.headCursor.seq;
          before = !response.complete ? response.nextCursor!.seq : null;
          live = true;
          push({ transcript: visible(), phase: "live", error: null, hasOlder: before !== null });
        } catch (error) {
          if (signal.aborted) return;
          push({ error: errorText(error), errorIsTransient: isTransientReadError(error) });
          await sleep(RETRY_SLEEP_MS, signal);
        }
      }
      let failed = false;
      while (!signal.aborted && !window.state.closed) {
        try {
          const request = new AbortController();
          const timer = setTimeout(() => request.abort(new DOMException("Session follow timed out", "TimeoutError")), REQUEST_GRACE_MS);
          let response: Response;
          try {
            response = await fetch(`${baseUrl(universeId, sessionId)}/follow?after=${cursor}`, {
              credentials: "same-origin", headers: { accept: "text/event-stream" },
              signal: AbortSignal.any([signal, request.signal]),
            });
          } finally { clearTimeout(timer); }
          if (!response.ok || !response.body || !response.headers.get("content-type")?.startsWith("text/event-stream")) {
            await response.body?.cancel();
            throw new SessionReadHttpError(response.status, "session follow failed");
          }
          const readOne = (seq: number) => fetchOneEvent(universeId, sessionId, seq, signal);
          // A connection starts without drafts; its first frame replaces those still shown.
          await consumeFollow(response.body, cursor, readOne, (events, state) => {
            if (signal.aborted) return false;
            window.append(events);
            cursor = state.cursor;
            drafts = state.drafts;
            failed = false;
            push({ transcript: visible(), error: null });
            return !window.state.closed;
          });
          if (signal.aborted || window.state.closed) break;
          await sleep(ROTATE_SLEEP_MS, signal);
        } catch (error) {
          if (signal.aborted) return;
          if (window.state.closed) break;
          const transient = error instanceof LightspeedTransportError ? error.transient : isTransientReadError(error);
          if (failed || !transient) {
            push({ error: errorText(error), errorIsTransient: transient });
            await sleep(RETRY_SLEEP_MS, signal);
          }
          failed = true;
        }
      }
      if (window.state.closed && drafts.length) {
        drafts = [];
        push({ transcript: visible(), error: null });
      }
    })();
    return () => {
      abort.abort();
      reconcileRef.current = () => undefined;
      olderRef.current = () => undefined;
    };
  }, [universeId, sessionId, scope]);

  return { ...(tail.scope === scope ? tail : initialState()), reconcileRuns: reconcile, loadOlder };
}

function baseUrl(universeId: string, sessionId: string) {
  return `/api/ui/universes/${encodeURIComponent(universeId)}/sessions/${encodeURIComponent(sessionId)}`;
}

export async function fetchHistory(universeId: string, sessionId: string, before: number | null, signal: AbortSignal): Promise<SessionEventsPage> {
  const params = new URLSearchParams({ direction: "backward", limit: String(PAGE_LIMIT) });
  if (before !== null) params.set("before", String(before));
  const page = await readPage<SessionEventsPage>(`${baseUrl(universeId, sessionId)}/events?${params}`, signal);
  const head = page.headCursor?.seq;
  const events = page.events ?? [];
  const first = events[0]?.cursor.seq;
  const through = before === null ? head : Math.min(head ?? 0, before - 1);
  // A server that ignores backward pagination must not make us accept an old
  // prefix and then jump over all recent messages. Check every history boundary
  // before mutating the cache or either continuation cursor.
  if (head === undefined || !Number.isSafeInteger(head) || head < 0 ||
      (through === 0 ? events.length !== 0 : events.at(-1)?.cursor.seq !== through) ||
      events.some((event, index) => event.cursor.seq !== (first ?? 0) + index) ||
      (page.complete
        ? (events.length > 0 && first !== 1) || page.nextCursor != null
        : first === undefined || first <= 1 || page.nextCursor?.seq !== first)) {
    throw new Error("Server did not return the requested recent history window");
  }
  return page;
}

/** The one event after `after`, which was too large for a follow frame. */
async function fetchOneEvent(universeId: string, sessionId: string, after: number, signal: AbortSignal): Promise<SessionEventsPage> {
  const params = new URLSearchParams({ limit: "1", after: String(after) });
  const request = new AbortController();
  const cancel = () => request.abort(signal.reason);
  signal.addEventListener("abort", cancel, { once: true });
  if (signal.aborted) cancel();
  // Bound a stalled connection. Leave room for auth, projection, and transport.
  const timeout = setTimeout(() => request.abort(
    new DOMException("Session event request timed out", "TimeoutError"),
  ), REQUEST_GRACE_MS);
  try {
    return await readPage(`${baseUrl(universeId, sessionId)}/events?${params}`, request.signal);
  } catch (error) {
    throw request.signal.aborted ? request.signal.reason : error;
  } finally {
    clearTimeout(timeout);
    signal.removeEventListener("abort", cancel);
  }
}

async function readPage<T>(url: string, signal: AbortSignal): Promise<T> {
  const res = await fetch(url, { credentials: "same-origin", signal });
  const answer = await readResponseBody(res);
  if (!res.ok) throw new SessionReadHttpError(res.status, answer.kind === "text" ? answer.text : undefined);
  // A page is always a JSON object. Anything else under a success status came
  // from something in front of the API and is reported, not read as a page.
  if (answer.kind === "text") throw new SessionReadHttpError(res.status, `not JSON: ${answer.text}`);
  if (answer.kind === "empty") throw new SessionReadHttpError(res.status, "empty response");
  return answer.value as T;
}

class SessionReadHttpError extends Error {
  constructor(readonly status: number, detail?: string) {
    super(`Reading session history failed (${status})${detail ? `: ${detail}` : ""}`);
  }
}

function errorText(error: unknown): string { return error instanceof Error ? error.message : String(error); }

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const done = () => { signal.removeEventListener("abort", done); clearTimeout(timer); resolve(); };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", done, { once: true });
  });
}
