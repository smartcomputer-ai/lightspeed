import { createContext, useContext, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { TranscriptSection } from "@/lib/sessions/run-sections";
import { prefersReducedMotion, subscribeReducedMotion } from "@/lib/reduced-motion";
import { RevealStore } from "@/lib/sessions/reveal";
import { cn } from "@/lib/utils";
import { RevealContext, type RevealScope } from "./text-reveal";

const MotionContext = createContext<(key: string) => boolean>(() => false);

/// Remember arrivals, including hidden work, so history and remounted replies
/// never replay their entrance. The first live snapshot is the baseline.
export function TranscriptMotionProvider({ sections, ready, historyRevision, children }: {
  sections: TranscriptSection[];
  ready: boolean;
  historyRevision: number;
  children: ReactNode;
}) {
  const previous = useRef({ ready: false, historyRevision, seen: new Set<string>() });
  const animateNew = ready && previous.current.ready && previous.current.historyRevision === historyRevision;
  const canAnimate = (key: string) => animateNew && !previous.current.seen.has(key);
  // Live text is paced by playheads that outlast their rows. Unlike an
  // entrance, writing is not held back while the box around it enters.
  const arrival = useRef(canAnimate);
  arrival.current = canAnimate;
  const [reveal] = useState<RevealScope>(() => ({ store: new RevealStore(), arrived: (key) => arrival.current(key) }));

  useLayoutEffect(() => {
    const seen = previous.current.seen;
    for (const section of sections) {
      if (section.kind === "run") {
        if (section.input) seen.add(section.input.key);
        if (section.reply) seen.add(section.reply.key);
        for (const entry of section.work) seen.add(entry.key);
        if (section.live || section.starting || section.work.length > 0) seen.add(`activity:${section.key}`);
      } else if (section.kind === "entry") {
        seen.add(section.entry.key);
      }
    }
    previous.current.ready = ready;
    previous.current.historyRevision = historyRevision;
  }, [sections, ready, historyRevision]);

  return (
    <RevealContext.Provider value={reveal}>
      <MotionContext.Provider value={canAnimate}>{children}</MotionContext.Provider>
    </RevealContext.Provider>
  );
}

export function TranscriptEntrance({ motionKey, immediate = false, className, children }: {
  motionKey: string;
  immediate?: boolean;
  className?: string;
  children: ReactNode;
}) {
  const canAnimate = useContext(MotionContext);
  const [entering, setEntering] = useState(() => !immediate && canAnimate(motionKey));
  const element = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const node = element.current;
    if (!entering || !node) return;
    if (immediate) {
      setEntering(false);
      return;
    }
    const finish = (event: AnimationEvent) => {
      if (event.target === node && event.animationName === "transcript-enter") setEntering(false);
    };
    const checkMotion = () => {
      if (prefersReducedMotion()) setEntering(false);
    };
    node.addEventListener("animationend", finish);
    node.addEventListener("animationcancel", finish);
    const unsubscribe = subscribeReducedMotion(checkMotion);
    checkMotion();
    return () => {
      node.removeEventListener("animationend", finish);
      node.removeEventListener("animationcancel", finish);
      unsubscribe();
    };
  }, [entering, immediate]);
  // When a whole activity box arrives, its contents move with it. Later
  // messages can enter individually only after its animation has finished.
  return (
    <MotionContext.Provider value={(key) => !entering && canAnimate(key)}>
      <div ref={element} className={cn("min-w-0", className, entering && !immediate && "transcript-enter")}>{children}</div>
    </MotionContext.Provider>
  );
}
