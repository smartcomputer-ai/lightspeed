import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { AnimatedLoadingIcon } from "@/components/ui/animated-loading-icon";
import { InfoBox } from "@/components/ui/info-box";
import { cn } from "@/lib/utils";

/// Why an action failed, as it says itself.
function reasonOf(thrown: unknown): string {
  const text = thrown instanceof Error ? thrown.message : typeof thrown === "string" ? thrown : "";
  return text.trim() || "Something went wrong. Try again.";
}

/// The question before an action that cannot be taken back: a title that
/// asks it, a sentence on what happens, Cancel and the action.
///
/// `onConfirm` may return a promise. While it runs the action shows progress
/// and the dialog cannot be dismissed. Once it resolves the dialog closes;
/// if it rejects the dialog stays open with the reason, ready to try again.
/// A handler that returns nothing closes the dialog at once.
///
/// The dialog fades out with its text in it, so keep what it names until it
/// is gone: hold `open` apart from the item it asks about.
export function ConfirmDialog({
  open,
  onOpenChange,
  onConfirm,
  title,
  description,
  children,
  confirmLabel,
  cancelLabel = "Cancel",
  tone = "danger",
  confirmDisabled = false,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Runs the action. Return its promise to keep the dialog open until it settles. */
  onConfirm: () => void | Promise<unknown>;
  /** The question: "Delete this bot?". */
  title: ReactNode;
  /** A sentence on what happens, and what stays. */
  description?: ReactNode;
  /** What is affected in more detail, or a field to type a name into. */
  children?: ReactNode;
  /** The action as a verb and its thing: "Delete bot". */
  confirmLabel: string;
  cancelLabel?: string;
  /** `danger` for what deletes or removes; `primary` for what is weighty but destroys nothing. */
  tone?: "danger" | "primary";
  /** Holds the action back, such as until a typed name matches. */
  confirmDisabled?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Each opening is a new question, without the last one's failure.
  const [wasOpen, setWasOpen] = useState(open);
  if (wasOpen !== open) {
    setWasOpen(open);
    if (open) {
      setBusy(false);
      setError(null);
    }
  }
  // Counts the questions, so an action that settles after its dialog was
  // closed or unmounted does not close, or fail, the one asked since.
  const question = useRef(0);
  useEffect(() => () => {
    question.current += 1;
  }, [open]);

  const confirm = async () => {
    if (busy) return;
    const asked = question.current;
    setError(null);
    try {
      const running = onConfirm();
      if (running) {
        setBusy(true);
        await running;
      }
    } catch (thrown) {
      if (asked !== question.current) return;
      setBusy(false);
      setError(reasonOf(thrown));
      return;
    }
    if (asked !== question.current) return;
    setBusy(false);
    onOpenChange(false);
  };

  return (
    <AlertDialog open={open} onOpenChange={(next) => { if (!busy) onOpenChange(next); }}>
      <AlertDialogContent className="max-h-[calc(100dvh-2rem)] overflow-y-auto wrap-anywhere">
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          {description && <AlertDialogDescription>{description}</AlertDialogDescription>}
        </AlertDialogHeader>
        {(children || error) && (
          <div className="grid min-w-0 gap-4 text-sm">
            {children}
            {error && <InfoBox tone="error">{error}</InfoBox>}
          </div>
        )}
        <AlertDialogFooter>
          {/* First in the page, so it has the focus when the dialog opens. */}
          <AlertDialogCancel disabled={busy}>{cancelLabel}</AlertDialogCancel>
          {/* Running, it is only marked unavailable: disabled, it would drop the focus. */}
          <AlertDialogAction
            aria-busy={busy || undefined}
            aria-disabled={busy || undefined}
            disabled={confirmDisabled && !busy}
            className={cn(tone === "danger" && "bg-destructive text-white hover:bg-destructive/90", busy && "cursor-default")}
            onClick={() => void confirm()}
          >
            {busy && <AnimatedLoadingIcon active />}
            {confirmLabel}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
