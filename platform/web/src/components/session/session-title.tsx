import { useLayoutEffect, useRef, useState } from "react";
import { prefersReducedMotion } from "@/lib/reduced-motion";
import { cn } from "@/lib/utils";

export const UNNAMED_SESSION_TITLE = "New session";

/// Each row and detail pane is keyed by session. The first title is already
/// current, including when the initial read resolves after navigation.
export function SessionTitle({ name }: { name?: string | null }) {
  const displayName = name?.trim();
  const title = displayName || UNNAMED_SESSION_TITLE;
  const previous = useRef(title);
  const incoming = useRef<HTMLSpanElement>(null);
  const [outgoing, setOutgoing] = useState<string | null>(null);
  useLayoutEffect(() => {
    const node = incoming.current;
    const last = previous.current;
    previous.current = title;
    // On mobile the list stays mounted behind the detail. A hidden title
    // would start its animation only when the user navigates back.
    if (!node || last === title || prefersReducedMotion() || node.checkVisibility?.() === false) {
      setOutgoing(null);
      return;
    }
    setOutgoing(last);
    const finish = () => setOutgoing(null);
    node.addEventListener("animationend", finish, { once: true });
    node.addEventListener("animationcancel", finish, { once: true });
    return () => {
      node.removeEventListener("animationend", finish);
      node.removeEventListener("animationcancel", finish);
    };
  }, [title]);

  return (
    <span key={title} className="relative block">
      {outgoing && (
        <span aria-hidden className={cn("session-title-out pointer-events-none absolute inset-0 truncate select-none motion-reduce:hidden",
          outgoing === UNNAMED_SESSION_TITLE && "text-muted-foreground")}>
          {outgoing}
        </span>
      )}
      <span
        ref={incoming}
        className={cn("block truncate", !displayName && "text-muted-foreground", outgoing && "session-title-in")}
      >
        {title}
      </span>
    </span>
  );
}
