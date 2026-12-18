import { useId, useRef, useState, type ReactNode } from "react";
import { ExpandIcon, FailedIcon } from "@/icons";
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { CodeBlock } from "@/components/ui/code-block";
import { cn } from "@/lib/utils";

/// One thing that went wrong and can be named: a field, a row, a file.
export type ErrorCause = {
  label: string;
  message: string;
  /** Where it is in technical terms, such as a path into the document. */
  hint?: string;
};

/// What an action says when it failed: a title naming what failed, a
/// sentence on why and where things stand, the causes it can point at, and
/// the full report behind a toggle, ready to copy.
///
/// It shows what it is given. Putting together the report (status, request
/// id, log) is the caller's job, as is leaving secrets out of it.
///
/// The dialog fades out with its text in it, so keep the error until it is
/// gone: hold `open` apart from the error it explains.
export function ErrorDialog({
  open,
  onOpenChange,
  title,
  message,
  causes = [],
  causesLabel = "What went wrong",
  details,
  detailsLabel = "Error report",
  defaultDetailsOpen = false,
  actions,
  size = "default",
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** What failed, in a few words: "Couldn't save the bot". */
  title: ReactNode;
  /** Why, and where things stand now: "Your changes are still here." */
  message?: ReactNode;
  causes?: readonly ErrorCause[];
  /** The heading over the causes, such as "Files left out". */
  causesLabel?: string;
  /** The full diagnostic text, behind the details toggle. */
  details?: string;
  /** What the report's header says. */
  detailsLabel?: string;
  /** Start with the report showing. */
  defaultDetailsOpen?: boolean;
  /** Buttons after Close, such as Try again. */
  actions?: ReactNode;
  /** `lg` for reports with long lines. */
  size?: "default" | "lg";
}) {
  const [showDetails, setShowDetails] = useState(defaultDetailsOpen);
  // Each failure starts afresh, whatever was open for the last one.
  const [wasOpen, setWasOpen] = useState(open);
  if (wasOpen !== open) {
    setWasOpen(open);
    if (open) setShowDetails(defaultDetailsOpen);
  }
  const closeButton = useRef<HTMLButtonElement>(null);
  const causesId = useId();
  const detailsId = useId();
  const detailsShown = showDetails && details !== undefined;
  const hasBody = causes.length > 0 || detailsShown;
  return (
    <AlertDialog open={open} onOpenChange={(next) => onOpenChange(next)}>
      <AlertDialogContent
        // On Close, so Enter leaves the dialog rather than trying again.
        initialFocus={closeButton}
        className={cn(
          "max-h-[min(92dvh,800px)] overflow-y-auto wrap-anywhere",
          // A bare error can itself be long (a failed path, for example).
          // Keep the actions in view while the message or report scrolls.
          hasBody ? "grid-rows-[auto_minmax(0,1fr)_auto]" : "grid-rows-[minmax(0,1fr)_auto]",
          size === "lg" && "data-[size=default]:sm:max-w-2xl"
        )}
      >
        {/* On a phone too, the title starts beside its icon. */}
        <AlertDialogHeader className={cn("place-items-start text-left", !hasBody && "overflow-y-auto")}>
          <AlertDialogTitle className="flex items-start gap-2">
            <span className="flex h-lh items-center" aria-hidden><FailedIcon className="size-5 shrink-0 text-destructive" /></span>
            {title}
          </AlertDialogTitle>
          {message && <AlertDialogDescription>{message}</AlertDialogDescription>}
        </AlertDialogHeader>
        {hasBody && (
          <div className="-mx-6 grid min-h-0 content-start gap-4 overflow-y-auto px-6 text-sm">
            {causes.length > 0 && (
              <div className="grid gap-2 rounded-lg border border-(--note-error-border) bg-(--note-error-background) px-3.5 py-3">
                <p id={causesId} className="text-xs font-semibold text-(--note-error-title)">{causesLabel}</p>
                <ul aria-labelledby={causesId} className="grid gap-2">
                  {causes.map((cause, index) => (
                    <li key={index} className="min-w-0 wrap-anywhere">
                      <span className="font-medium">{cause.label}</span>
                      <span className="text-foreground/80">: {cause.message}</span>
                      {cause.hint && <span className="block font-mono text-[11px] text-muted-foreground">{cause.hint}</span>}
                    </li>
                  ))}
                </ul>
              </div>
            )}
            {detailsShown && <CodeBlock id={detailsId} language={detailsLabel} code={details} className="max-h-80" />}
          </div>
        )}
        <AlertDialogFooter>
          {details !== undefined && (
            <Button
              variant="ghost"
              className="sm:mr-auto"
              aria-expanded={detailsShown}
              aria-controls={detailsShown ? detailsId : undefined}
              onClick={() => setShowDetails(!showDetails)}
            >
              <ExpandIcon data-icon="inline-start" className={cn("transition-transform motion-reduce:transition-none", detailsShown && "rotate-90")} />
              {detailsShown ? "Hide details" : "Show details"}
            </Button>
          )}
          <AlertDialogCancel ref={closeButton}>Close</AlertDialogCancel>
          {actions}
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
