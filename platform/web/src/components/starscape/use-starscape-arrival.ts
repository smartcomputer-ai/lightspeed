import { useEffect, useState } from "react";
import { useReducedMotion } from "@/lib/reduced-motion";
import { SETTINGS, useSetting } from "@/lib/settings";
import { cn } from "@/lib/utils";

export const STARSCAPE_HOLD_MS = 2500;
export const STARSCAPE_FADE_OUT_MS = 1500;

type Phase = "shown" | "fading" | "gone";

/// Show a sky briefly on arrival, then unmount its renderer. Null means
/// the view isn't visible yet. An undefined key is a permanent preview.
export function useStarscapeArrival(key: string | null | undefined, skipOnMount = false): string | null {
  const [enabled] = useSetting(SETTINGS.starscape);
  const reduced = useReducedMotion();
  const [state, setState] = useState<{ key: typeof key; phase: Phase }>(() => ({
    key, phase: skipOnMount ? "gone" : "shown",
  }));
  useEffect(() => {
    if (state.key !== key) setState({ key, phase: "shown" });
    else if (state.phase === "gone") return;
    if (key == null) return;
    const fade = window.setTimeout(() => setState({ key, phase: "fading" }), STARSCAPE_HOLD_MS);
    const gone = window.setTimeout(() => setState({ key, phase: "gone" }), STARSCAPE_HOLD_MS + STARSCAPE_FADE_OUT_MS);
    return () => { window.clearTimeout(fade); window.clearTimeout(gone); };
    // Only a new arrival starts the timers.
  }, [key]);

  if (!enabled || key === null) return null;
  if (key === undefined) return "";
  const phase = state.key === key ? state.phase : "shown";
  if (reduced || phase === "gone") return null;
  return cn("transition-opacity duration-[1500ms] ease-out", phase === "fading" && "opacity-0");
}
