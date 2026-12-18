import { useCallback, useEffect, useRef, useState, type ReactNode, type RefObject } from "react";

import { Button, useInButtonGroup, type ButtonVariant } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { collectHelp, helpOutputProps, listenForHelp, type HelpEntry } from "@/components/ui/help-target";
import { HelpTopicBody, HelpTourStep } from "@/components/ui/help-tour";
import { HelpIcon, HelpManualIcon, HelpShowMeIcon, HelpTourIcon } from "@/icons";

/// A screen's help: one button that offers the page manual (every topic on
/// the screen, to read in one place) and a guided tour (the same topics, one
/// step at a time, each pointing at its feature). Both read the topics
/// attached with `helpTarget` (ui/help-target) to the features a reader can
/// see now, so a feature documents itself once, where it is used, and
/// hidden features join the help when they appear.
///
/// The tour needs at least two topics; with fewer the menu offers the
/// manual alone. From a manual topic, "Show me" starts the tour at that
/// topic's feature, and "Back to manual" returns to it.

type View = "manual" | "tour" | null;

/// Where a tour started from the manual came from: a topic's "Show me" (by
/// entry key) or the manual's footer. It decides where focus lands when
/// the reader goes back to the manual.
type ManualOrigin = number | "footer" | null;

type HelpMenuOptions = {
  /** Look for topics only in this element. Defaults to the whole document. */
  scope?: RefObject<Element | null>;
  /** The manual's title, such as the screen's name. */
  manualTitle?: string;
  /** Show the menu open on mount (for documentation). */
  defaultOpen?: boolean;
};

export function HelpMenu({ variant, align = "end", className, ...options }: HelpMenuOptions & {
  /** Inherits the button group's look, or defaults to outline on its own. */
  variant?: ButtonVariant;
  /** The menu's alignment to the button: end for a button at the right edge. */
  align?: "start" | "center" | "end";
  className?: string;
}) {
  const grouped = useInButtonGroup();
  return (
    <DropdownMenuWithHelp {...options}>
      {({ trigger, items }) => (
        <>
          <DropdownMenuTrigger
            ref={trigger}
            data-slot="help-menu-trigger"
            render={<Button variant={variant ?? (grouped ? undefined : "outline")} size="icon-sm" aria-label="Help" className={className} />}
          >
            <HelpIcon />
          </DropdownMenuTrigger>
          <DropdownMenuContent notch align={align} className="w-auto min-w-48">
            {items}
          </DropdownMenuContent>
        </>
      )}
    </DropdownMenuWithHelp>
  );
}

/// Keep the manual and tour mounted outside the popup, even when the
/// help items are in a submenu. Focus returns to the root menu's trigger.
export function DropdownMenuWithHelp({ scope, manualTitle = "Page manual", defaultOpen = false, children }: HelpMenuOptions & {
  children: (help: { trigger: RefObject<HTMLButtonElement | null>; items: ReactNode }) => ReactNode;
}) {
  const trigger = useRef<HTMLButtonElement>(null);
  const footerButton = useRef<HTMLButtonElement>(null);
  const manualBody = useRef<HTMLDivElement>(null);
  const showMeButtons = useRef(new Map<number, HTMLButtonElement>());
  const [menuOpen, setMenuOpen] = useState(defaultOpen);
  const [view, setView] = useState<View>(null);
  // The view chosen while an overlay (the menu, the manual) is still
  // closing, opened once it has: its scroll lock and focus return would
  // otherwise undo the tour's scrolling and focus.
  const pending = useRef<View>(null);
  const [origin, setOrigin] = useState<ManualOrigin>(null);
  const [entries, setEntries] = useState<HelpEntry[]>([]);
  // The tour's step, by element so it survives topics appearing or
  // reordering, with its index as the fallback when that element is gone.
  const [step, setStep] = useState<{ element?: Element; index: number }>({ index: 0 });
  const found = entries.findIndex((entry) => entry.element === step.element);
  const index = found >= 0 ? found : Math.min(step.index, entries.length - 1);
  const entry = entries[index];
  const canTour = entries.length > 1;

  const read = useCallback((): HelpEntry[] => {
    const root = scope ? scope.current : document;
    return root ? collectHelp(root) : [];
  }, [scope]);

  // Shown open on mount: the menu needs its topics to know whether to offer the tour.
  useEffect(() => {
    if (defaultOpen) setEntries(read());
  }, [defaultOpen, read]);

  // While the manual or tour is open, follow the screen: topics appear,
  // disappear and reorder as it changes. Changes from one commit are
  // coalesced into a single read per frame; the help's own output is
  // ignored, so the tour's moving spotlight does not trigger reads.
  useEffect(() => {
    const root = view && (scope ? scope.current : document);
    if (!root) return;
    let frame = 0;
    const refresh = () => {
      if (frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        const next = collectHelp(root);
        // A tour of one is no tour: show that topic in the manual instead.
        if (view === "tour" && next.length < 2) setView("manual");
        setEntries((previous) =>
          previous.length === next.length && previous.every((old, i) => old.element === next[i]?.element && old.topic === next[i]?.topic)
            ? previous
            : next,
        );
      });
    };
    const unsubscribe = listenForHelp(refresh);
    const observer = new MutationObserver((records) => {
      if (records.some((record) => !insideHelpOutput(record.target))) refresh();
    });
    observer.observe(root, {
      subtree: true,
      childList: true,
      attributes: true,
      attributeFilter: ["hidden", "inert", "class", "style", "open"],
    });
    window.addEventListener("resize", refresh);
    refresh();
    return () => {
      unsubscribe();
      observer.disconnect();
      window.removeEventListener("resize", refresh);
      cancelAnimationFrame(frame);
    };
  }, [view, scope]);

  /// From the menu: reads the screen and opens a view, from its first
  /// topic, once the menu has closed; a tour with fewer than two topics
  /// opens the manual instead.
  const choose = (next: "manual" | "tour") => {
    const topics = read();
    setEntries(topics);
    setOrigin(null);
    setStep({ element: topics[0]?.element, index: 0 });
    pending.current = next === "tour" && topics.length < 2 ? "manual" : next;
  };
  /// Opens what `choose` left pending, once the overlay before it is gone.
  const openPending = () => {
    if (!pending.current) return;
    setView(pending.current);
    pending.current = null;
  };
  const close = () => {
    pending.current = null;
    setView(null);
    setOrigin(null);
    trigger.current?.focus({ preventScroll: true });
  };
  const move = (to: number) => setStep({ element: entries[to]?.element, index: to });
  /// From the manual: leave it and tour from topic `at`.
  const tourFrom = (at: number, from: Exclude<ManualOrigin, null>) => {
    setOrigin(from);
    move(at);
    pending.current = "tour";
    setView(null);
  };

  return (
    <>
      <DropdownMenu
        open={menuOpen}
        onOpenChange={(open) => {
          if (open) {
            // The tour is offered only with two topics or more.
            setEntries(read());
            // Opened during a tour (the page stays usable under it), the menu replaces it.
            setView(null);
          }
          setMenuOpen(open);
        }}
        onOpenChangeComplete={(open) => {
          if (!open) openPending();
        }}
      >
        {children({
          trigger,
          items: (
            <>
              <DropdownMenuItem onClick={() => choose("manual")}>
                <HelpManualIcon />
                Page manual
              </DropdownMenuItem>
              {canTour && (
                <DropdownMenuItem onClick={() => choose("tour")}>
                  <HelpTourIcon />
                  Start guided tour
                </DropdownMenuItem>
              )}
            </>
          ),
        })}
      </DropdownMenu>

      <Dialog
        open={view === "manual"}
        onOpenChange={(open) => {
          if (!open) close();
        }}
        onOpenChangeComplete={(open) => {
          if (!open) openPending();
        }}
      >
        <DialogContent
          {...helpOutputProps}
          // Back from the tour, focus returns to where the reader left;
          // opened from the menu, it goes to the text, which the arrow keys
          // then scroll (the first Show me would light up for no reason).
          initialFocus={() => (origin === "footer" ? footerButton.current : origin !== null ? showMeButtons.current.get(origin) : null) ?? manualBody.current ?? true}
          // Leaving for the tour, the tour's step takes focus instead.
          finalFocus={() => (pending.current ? false : (trigger.current ?? true))}
          className="max-h-[min(92dvh,800px)] grid-rows-[auto_minmax(0,1fr)_auto] sm:max-w-2xl"
        >
          <DialogHeader>
            <DialogTitle>{manualTitle}</DialogTitle>
          </DialogHeader>
          <div ref={manualBody} tabIndex={-1} className="-mx-6 min-h-0 overflow-y-auto px-6 outline-none">
            {entries.length ? (
              <div className="grid divide-y">
                {entries.map(({ topic, key }, i) => (
                  <section key={key} className="min-w-0 py-4 first:pt-0 last:pb-0">
                    {/* With a fine pointer, Show me appears on hovering or tabbing to the heading; it keeps its room, so the heading never shifts. */}
                    <div className="group/help-heading mb-1.5 flex w-fit max-w-full items-center gap-1">
                      <h3 className="font-heading text-base font-semibold">{topic.title}</h3>
                      {canTour && (
                        <Button
                          ref={(button) => {
                            if (button) showMeButtons.current.set(key, button);
                            else showMeButtons.current.delete(key);
                          }}
                          variant="ghost"
                          size="icon-xs"
                          aria-label={`Show me: ${topic.title}`}
                          title="Show me"
                          className="pointer-fine:opacity-0 group-hover/help-heading:opacity-100 group-focus-within/help-heading:opacity-100"
                          onClick={() => tourFrom(i, key)}
                        >
                          <HelpShowMeIcon />
                        </Button>
                      )}
                    </div>
                    <HelpTopicBody topic={topic} />
                  </section>
                ))}
              </div>
            ) : (
              <p className="text-sm text-muted-foreground">This screen has no help topics yet.</p>
            )}
          </div>
          {canTour && (
            <DialogFooter>
              <Button ref={footerButton} onClick={() => tourFrom(0, "footer")}>
                <HelpTourIcon data-icon="inline-start" />
                Start guided tour
              </Button>
            </DialogFooter>
          )}
        </DialogContent>
      </Dialog>

      {view === "tour" && canTour && entry && (
        <HelpTourStep
          key={entry.key}
          entry={entry}
          index={index}
          total={entries.length}
          onMove={move}
          onClose={close}
          onBackToManual={origin === null ? undefined : () => setView("manual")}
        />
      )}
    </>
  );
}

/// Whether a mutation happened inside the help's own output (the manual,
/// the tour step, the spotlight), which says nothing about the screen.
function insideHelpOutput(node: Node): boolean {
  const element = node instanceof Element ? node : node.parentElement;
  return !!element?.closest("[data-help-output]");
}
