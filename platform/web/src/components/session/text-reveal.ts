import { createContext, useContext, useEffect, useReducer } from "react";
import { isFollowDraft } from "@/lib/sessions/follow";
import { useReducedMotion } from "@/lib/reduced-motion";
import type { RevealStore } from "@/lib/sessions/reveal";

/// What a transcript gives its rows so live text can be paced: the playheads,
/// and whether an entry arrived while the view was live (history never moves).
export interface RevealScope {
  store: RevealStore;
  arrived(key: string): boolean;
}

export const RevealContext = createContext<RevealScope | null>(null);

export interface RevealedText {
  /// The part of the text to draw now.
  text: string;
  /// Source offset from which words are new, for the fade; null when the
  /// text is settled and should be drawn plainly.
  freshFrom: number | null;
  /// The text is being written, or continues a draft that was: its row is
  /// already in front of the reader and must not make an entrance.
  writing: boolean;
}

/// Thinking and assistant text of the same run are separate streams.
export function revealSlot(runId: string | undefined, kind: "assistant" | "reasoning"): string | null {
  return runId ? JSON.stringify([runId, kind]) : null;
}

/// Pace an entry's text. Live drafts are written out at a steady speed, and
/// the committed entry that replaces a draft finishes its sentence. Everything
/// else, and everything under reduced motion, is returned whole.
export function useTextReveal(key: string, text: string, slot: string | null): RevealedText {
  const scope = useContext(RevealContext);
  const reduced = useReducedMotion();
  const [, redraw] = useReducer((count: number) => count + 1, 0);
  const live = isFollowDraft({ key });
  const store = reduced ? undefined : scope?.store;
  const head = store?.open(key, text, { slot, live, arrived: scope!.arrived(key) }) ?? null;

  useEffect(() => {
    if (!head || !store) return;
    let frame = 0;
    const tick = (now: number) => {
      if (head.step(live, now)) redraw();
      if (head.busy) {
        frame = requestAnimationFrame(tick);
      } else if (!live) {
        // Fully written and faded: from here on it is an ordinary entry.
        store.close(key);
        redraw();
      }
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [head, store, key, live, text]);

  if (!head) return { text, freshFrom: null, writing: false };
  if (!live && !head.busy) return { text, freshFrom: null, writing: true };
  return { text: text.slice(0, head.shown), freshFrom: head.fresh, writing: true };
}
