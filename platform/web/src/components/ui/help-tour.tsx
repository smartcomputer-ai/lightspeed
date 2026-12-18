import { useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { Popover as PopoverPrimitive } from "@base-ui/react/popover";

import { Button } from "@/components/ui/button";
import { helpOutputProps, type HelpEntry, type HelpTopic } from "@/components/ui/help-target";
import { NOTCH_CLASS, NOTCH_OFFSET } from "@/components/ui/notch";
import { DialogCloseIcon, NextStepIcon, PreviousStepIcon } from "@/icons";
import { cn } from "@/lib/utils";

/// The guided tour's parts for the help menu (ui/help-menu): one step at a
/// time, as a non-modal popover pointing at the feature it explains, over a
/// spotlight that dims the rest of the screen. The page stays usable, so
/// the reader can try the feature while its step is open.

/// How far the spotlight's frame stands off its target, so its outline
/// does not sit on the target's own border.
const SPOTLIGHT_PADDING = 4;

/// A topic's content, as the manual and the tour show it. Plain text keeps
/// its line breaks; rich content gets light prose styles (paragraph gaps,
/// list markers, emphasis), so topics can be written as bare elements. A
/// function is called only here, while the topic is read.
export function HelpTopicBody({ topic, className }: { topic: HelpTopic; className?: string }) {
  const content = typeof topic.content === "function" ? topic.content() : topic.content;
  return (
    <div
      data-slot="help-topic-body"
      className={cn(
        "min-w-0 text-sm leading-relaxed text-foreground/80",
        "[&>*+*]:mt-2 [&_ol]:list-decimal [&_ol]:pl-5 [&_ul]:list-disc [&_ul]:pl-5 [&_li+li]:mt-1",
        "[&_strong]:font-medium [&_strong]:text-foreground [&_code]:font-mono [&_code]:text-[0.85em]",
        className,
      )}
    >
      {typeof content === "string" ? <p className="whitespace-pre-line">{content}</p> : content}
    </div>
  );
}

/// One step of the tour. It scrolls its target into view, marks it with
/// `data-help-current` and focuses its own heading, so a screen reader
/// announces the step. Escape and the close button end the tour; a click
/// elsewhere does not, so the reader can explore the page around it.
export function HelpTourStep({ entry, index, total, onMove, onClose, onBackToManual }: {
  entry: HelpEntry;
  /** This step's place in the tour, from 0. */
  index: number;
  total: number;
  onMove: (index: number) => void;
  onClose: () => void;
  /** Shown as "Back to manual" when the tour was started from the manual. */
  onBackToManual?: () => void;
}) {
  const heading = useRef<HTMLHeadingElement>(null);
  const target = entry.element;
  const last = index + 1 >= total;
  // Keep the step names accessible when only the arrows fit beside Back to manual.
  const stepLabel = onBackToManual && "@max-[19rem]/steps:sr-only";
  // A tall, narrow target (a sidebar, a column) leaves no room above or
  // below once centred, so the step goes beside it.
  const box = target.getBoundingClientRect();
  const beside = box.height > window.innerHeight / 2 && box.width < window.innerWidth / 2;

  // Before paint: the popover then positions against the scrolled target.
  useLayoutEffect(() => {
    target.setAttribute("data-help-current", "");
    target.scrollIntoView?.({ block: "center", inline: "nearest", behavior: "instant" });
    return () => target.removeAttribute("data-help-current");
  }, [target]);

  return (
    <>
      <HelpSpotlight target={target} />
      <PopoverPrimitive.Root
        open
        // Only Escape closes it here; an outside press or focus leaving is the
        // reader trying the feature, and the step stays.
        onOpenChange={(open, details) => {
          if (!open && details.reason === "escape-key") onClose();
        }}
      >
        <PopoverPrimitive.Portal>
          <PopoverPrimitive.Positioner
            {...helpOutputProps}
            anchor={target}
            side={beside ? "right" : "bottom"}
            align="center"
            sideOffset={NOTCH_OFFSET + SPOTLIGHT_PADDING}
            collisionPadding={8}
            // It stays on screen when its target scrolls away, so the tour's
            // controls are always in reach.
            sticky
            // The popover's border, and its notch's, in the primary color: the
            // same frame as the spotlight around the target.
            className="isolate z-[60] outline-none [--surface-popover-border:var(--primary)]"
          >
            <PopoverPrimitive.Popup
              data-slot="help-tour-step"
              initialFocus={heading}
              // The help menu returns focus to its button when the tour ends.
              finalFocus={false}
              className="grid w-[min(24rem,calc(100vw-2rem))] max-h-(--available-height) origin-(--transform-origin) grid-cols-1 grid-rows-[auto_auto_minmax(0,1fr)_auto] rounded-(--surface-popover-radius) bg-(--surface-popover) p-4 text-popover-foreground shadow-(--surface-popover-shadow) inset-ring-(length:--surface-popover-border-width) inset-ring-(color:--surface-popover-border) outline-none surface-filter-popover duration-(--popover-transition-duration) data-open:animate-in data-open:fade-in-0"
            >
              <div className="flex items-center justify-between gap-2">
                <PopoverPrimitive.Description className="text-xs text-muted-foreground">
                  Step {index + 1} of {total}
                </PopoverPrimitive.Description>
                <Button variant="ghost" size="icon-xs" aria-label="Close the tour" onClick={onClose}>
                  <DialogCloseIcon />
                </Button>
              </div>
              <PopoverPrimitive.Title
                ref={heading}
                tabIndex={-1}
                className="mb-2 font-heading text-base leading-snug font-semibold outline-none"
              >
                {entry.topic.title}
              </PopoverPrimitive.Title>
              {/* Long instructions scroll on their own, so the controls stay in reach. */}
              <div className="max-h-[35dvh] min-h-0 overflow-y-auto">
                <HelpTopicBody topic={entry.topic} />
              </div>
              <div className="@container/steps mt-4 grid grid-cols-[1fr_auto_1fr] items-center gap-1">
                <Button variant="outline" size="sm" className="justify-self-start" disabled={index === 0} onClick={() => onMove(index - 1)}>
                  <PreviousStepIcon data-icon="inline-start" />
                  <span className={stepLabel}>Previous</span>
                </Button>
                {onBackToManual && (
                  <Button variant="ghost" size="sm" onClick={onBackToManual}>Back to manual</Button>
                )}
                <Button size="sm" className="col-start-3 justify-self-end" onClick={() => (last ? onClose() : onMove(index + 1))}>
                  {last ? "Finish" : (
                    <>
                      <span className={stepLabel}>Next</span>
                      <NextStepIcon data-icon="inline-end" />
                    </>
                  )}
                </Button>
              </div>
            </PopoverPrimitive.Popup>
            {/* Beside the popup, not in it: the popup scrolls and would clip it. */}
            <PopoverPrimitive.Arrow data-slot="help-tour-notch" className={NOTCH_CLASS} />
          </PopoverPrimitive.Positioner>
        </PopoverPrimitive.Portal>
      </PopoverPrimitive.Root>
    </>
  );
}

/// Dims the screen around a target and frames it in the primary color. It
/// only draws: the page under it stays clickable. The frame follows the
/// target as it scrolls or resizes, and is cut to what its scrolling
/// containers show, so a target half scrolled out of a pane is framed only
/// where it can be seen.
function HelpSpotlight({ target }: { target: Element }) {
  const frame = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const box = frame.current;
    if (!box) return;
    const clips = clippingAncestors(target);
    const place = () => {
      let { left, top, right, bottom } = target.getBoundingClientRect();
      for (const clip of clips) {
        const bounds = clip.getBoundingClientRect();
        left = Math.max(left, bounds.left);
        top = Math.max(top, bounds.top);
        right = Math.min(right, bounds.right);
        bottom = Math.min(bottom, bounds.bottom);
      }
      const visible = right > left && bottom > top;
      // Hidden entirely, the whole screen dims and nothing is framed.
      box.style.visibility = visible ? "" : "hidden";
      box.style.left = `${left - SPOTLIGHT_PADDING}px`;
      box.style.top = `${top - SPOTLIGHT_PADDING}px`;
      box.style.width = `${Math.max(0, right - left) + 2 * SPOTLIGHT_PADDING}px`;
      box.style.height = `${Math.max(0, bottom - top) + 2 * SPOTLIGHT_PADDING}px`;
    };
    place();
    // Scrolling and resizing move the target at once; a size change of the
    // target itself is coalesced to one update per frame.
    let pending = 0;
    const schedule = () => {
      if (!pending) pending = requestAnimationFrame(() => { pending = 0; place(); });
    };
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, { capture: true, passive: true });
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(schedule);
    observer?.observe(target);
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, { capture: true });
      observer?.disconnect();
      cancelAnimationFrame(pending);
    };
  }, [target]);
  return createPortal(
    <div {...helpOutputProps} data-slot="help-spotlight" aria-hidden className="pointer-events-none fixed inset-0 isolate z-50 overflow-hidden">
      {/* The frame's spread shadow is the dimming: everything but the frame. */}
      <div
        ref={frame}
        className="absolute rounded-md shadow-[0_0_0_200vmax_color-mix(in_oklab,var(--surface-backdrop)_55%,transparent)] outline-2 outline-primary forced-colors:outline-[Highlight]"
      />
    </div>,
    document.body,
  );
}

/// The target's ancestors that clip what overflows them, nearest first.
function clippingAncestors(element: Element): HTMLElement[] {
  const clips: HTMLElement[] = [];
  for (let parent = element.parentElement; parent && parent !== document.body && parent !== document.documentElement; parent = parent.parentElement) {
    const { overflowX, overflowY } = getComputedStyle(parent);
    if (/auto|scroll|hidden|clip/.test(overflowX + overflowY)) clips.push(parent);
  }
  return clips;
}
